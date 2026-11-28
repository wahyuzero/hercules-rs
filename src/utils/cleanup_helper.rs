#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/utils/cleanup_helper.py`.
//!
//! Aggregates resource-cleanup errors without losing cancellation: if any
//! collected error is a cancellation, it takes precedence over the plain
//! group raise so a cancelled run still behaves like a cancelled run.
//!
//! Documented adaptation: Rust has no `asyncio.CancelledError`; the port is
//! generic over an error type with a cancellation marker
//! ([`CleanupException::is_cancelled`]). The upstream
//! `BaseExceptionGroup("Other resource cleanup failures", others)` attached
//! as `__cause__` is modeled by [`CancelledErrorGroup`].

use std::fmt;

/// Cancellation marker for cleanup errors (upstream: `asyncio.CancelledError`).
pub trait CleanupException {
    /// True when this error is a cancellation (upstream `CancelledError`).
    fn is_cancelled(&self) -> bool;
}

/// The re-raised cancellation with the remaining errors attached
/// (upstream raises the `CancelledError` with a `BaseExceptionGroup` as
/// `__cause__`).
#[derive(Debug)]
pub struct CancelledErrorGroup<'a, E> {
    /// The cancelled error being re-raised.
    pub cancelled: &'a E,
    /// The other collected errors ("Other resource cleanup failures" group).
    pub others: Vec<&'a E>,
}

impl<E> fmt::Display for CancelledErrorGroup<'_, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // CancelledError has no message; the cause group names the others.
        if self.others.is_empty() {
            write!(f, "CancelledError")
        } else {
            write!(
                f,
                "CancelledError: caused by BaseExceptionGroup: Other resource cleanup failures ({} sub-exception(s))",
                self.others.len()
            )
        }
    }
}

impl<E: fmt::Debug> std::error::Error for CancelledErrorGroup<'_, E> {}

/// `raise_if_cancelled(errors)` — returns `Err(CancelledErrorGroup)` when any
/// collected error is a cancellation (logging first, like upstream), `Ok(())`
/// otherwise. Raising the plain aggregate group is left to the caller.
pub fn raise_if_cancelled<E>(errors: &[E], is_cancelled: impl Fn(&E) -> bool) -> Result<(), CancelledErrorGroup<'_, E>> {
    for (index, error) in errors.iter().enumerate() {
        if is_cancelled(error) {
            let other_errors: Vec<&E> = errors
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != index)
                .map(|(_, e)| e)
                .collect();
            if !other_errors.is_empty() {
                crate::log_error!(
                    "Cancellation during cleanup; re-raising it with {} other cleanup error(s) attached.",
                    other_errors.len()
                );
            }
            return Err(CancelledErrorGroup {
                cancelled: error,
                others: other_errors,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    enum TestError {
        Cancelled,
        TimedOut(String),
        SocketClosed,
    }

    impl CleanupException for TestError {
        fn is_cancelled(&self) -> bool {
            matches!(self, TestError::Cancelled)
        }
    }

    #[test]
    fn no_cancellation_is_ok() {
        let errors = vec![
            TestError::TimedOut("db close".into()),
            TestError::SocketClosed,
        ];
        assert!(raise_if_cancelled(&errors, |e| e.is_cancelled()).is_ok());
        assert!(raise_if_cancelled::<TestError>(&[], |e| e.is_cancelled()).is_ok());
    }

    #[test]
    fn cancellation_is_re_raised_with_others_attached() {
        let errors = vec![
            TestError::TimedOut("db close".into()),
            TestError::Cancelled,
            TestError::SocketClosed,
        ];
        let err = raise_if_cancelled(&errors, |e| e.is_cancelled()).unwrap_err();
        assert_eq!(*err.cancelled, TestError::Cancelled);
        assert_eq!(err.others.len(), 2);
        let msg = err.to_string();
        assert!(msg.starts_with("CancelledError"));
        assert!(msg.contains("Other resource cleanup failures (2 sub-exception(s))"));
    }

    #[test]
    fn lone_cancellation_has_empty_group() {
        let errors = vec![TestError::Cancelled];
        let err = raise_if_cancelled(&errors, |e| e.is_cancelled()).unwrap_err();
        assert_eq!(err.others.len(), 0);
        assert_eq!(err.to_string(), "CancelledError");
    }
}
