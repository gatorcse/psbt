//! Optional notification when this thread starts waiting for a workspace lock.
//! Waits occur before a build has a reporter or a run log.

use std::cell::RefCell;
use std::rc::Rc;

type Listener = Rc<dyn Fn(&str)>;

thread_local! {
    static LISTENER: RefCell<Option<Listener>> = const { RefCell::new(None) };
}

/// Listen for contention during one synchronous operation. Nested operations
/// restore the previous listener, including during unwinding. Background worker
/// threads and unrelated client requests never inherit the listener.
pub fn with_lock_wait_listener<T>(listener: impl Fn(&str) + 'static, operation: impl FnOnce() -> T) -> T {
    struct Restore(Option<Listener>);
    impl Drop for Restore {
        fn drop(&mut self) {
            LISTENER.replace(self.0.take());
        }
    }
    let _restore = Restore(LISTENER.replace(Some(Rc::new(listener))));
    operation()
}

/// Without an active listener a lock wait is silent.
pub fn notify_lock_wait(message: &str) {
    // Drop the borrow before invoking client code that might nest a request.
    if let Some(listener) = LISTENER.with_borrow(Clone::clone) {
        listener(message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callbacks_are_thread_local_and_restore_after_nested_unwind() {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let record = |name: &'static str| {
            let seen = seen.clone();
            move |message: &str| seen.borrow_mut().push(format!("{name} {message}"))
        };
        with_lock_wait_listener(record("outer"), || {
            notify_lock_wait("before");
            std::thread::spawn(|| notify_lock_wait("other thread")).join().unwrap();
            let inner = record("inner");
            let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                with_lock_wait_listener(inner, || {
                    notify_lock_wait("nested");
                    panic!("request failed");
                });
            }));
            assert!(panic.is_err());
            notify_lock_wait("after");
        });
        notify_lock_wait("next request");
        assert_eq!(*seen.borrow(), ["outer before", "inner nested", "outer after"]);
    }
}
