//! A synchronous bridge to the async drivers, owned one per connection (`Future` is in the 2024 prelude; the workspace is edition 2021, so it is imported).
use std::future::Future;

use nook_core::{Error, Result};
use tokio::runtime::Builder;

/// What async drivers run on: one current-thread runtime per driver instance.
///
/// The workspace is sync end to end and `Driver` takes `&mut self`, which means one operation is
/// in flight per connection at a time — there is no work for a multi-threaded runtime to spread.
/// `block_on` is only ever called from sync context (the engine's own threads), never from inside
/// another runtime, so the current-thread runtime cannot re-enter itself. Two driver instances —
/// the worker's and the cancel sibling's — each get their own runtime and never block each other.
pub(crate) struct AsyncRt {
    runtime: tokio::runtime::Runtime,
}

impl AsyncRt {
    pub(crate) fn new() -> Result<Self> {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| Error::config(format!("async runtime: {e}")))?;
        Ok(AsyncRt { runtime })
    }

    pub(crate) fn block_on<F: Future>(&self, f: F) -> F::Output {
        self.runtime.block_on(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_on_runs_a_future_to_completion() {
        let rt = AsyncRt::new().expect("runtime");
        assert_eq!(rt.block_on(async { 41 + 1 }), 42);
    }

    #[test]
    fn separate_runtimes_do_not_block_each_other() {
        let a = AsyncRt::new().expect("runtime");
        let b = AsyncRt::new().expect("runtime");
        let x = a.block_on(async { "a" });
        let y = b.block_on(async { "b" });
        assert_eq!((x, y), ("a", "b"));
    }
}
