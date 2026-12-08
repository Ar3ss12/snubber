//! A minimal executor for the examples -- no Tokio, no dependency.
//!
//! `snubber` is runtime-agnostic: the crate ships NO executor, so an
//! example that awaits a crate future has to bring its own. This is the
//! smallest honest one: poll the future; if it parks, wait on a condvar
//! until a waker fires.
//!
//! APPLICATION code, not crate API. The crate's own rule applies here
//! too: a waker is a REAL object with a REAL address -- no `int as
//! `*const ()`` trickery -- so the executor cannot hide a pointer bug.
//!
//! `recv_async()` (the async reaper) parks the TASK through this waker;
//! the blocking `recv()` needs none of it.

use std::future::Future;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};

/// The waker: wakes the executor that is parked on this thread.
struct ThreadWaker {
    /// A wakeup happened; the executor must poll again.
    flag: Mutex<bool>,
    /// The signal for that flag.
    signal: Condvar,
}

impl ThreadWaker {
    fn new() -> Self {
        Self {
            flag: Mutex::new(false),
            signal: Condvar::new(),
        }
    }
}

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let mut flag = self.flag.lock().expect("executor flag lock");
        *flag = true;
        self.signal.notify_all();
    }
}

/// Drive `future` to completion on the CURRENT thread.
///
/// The thread parks (zero CPU) between polls and is unparked by the
/// waker -- the same shape as a runtime's executor, small enough to read
/// in one sitting.
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = core::pin::pin!(future);
    let inner = Arc::new(ThreadWaker::new());
    let waker = Waker::from(Arc::clone(&inner));
    let mut context = Context::from_waker(&waker);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => return value,
            Poll::Pending => {
                let mut flag = inner.flag.lock().expect("executor flag lock");
                while !*flag {
                    flag = inner.signal.wait(flag).expect("executor signal wait");
                }
                *flag = false;
            }
        }
    }
}
