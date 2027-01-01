//! Serialized access to a caller-owned filesystem state.

use std::sync::Mutex;

use crate::types::Error;

/// A failed access, distinct from errors returned by the filesystem operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessError {
    /// The operation failed and the state requires explicit recovery.
    Operation(Error),
    /// An earlier operation failed and no successful recovery has run.
    NeedsRecovery,
    /// A callback panicked while holding the lock; this wrapper is unusable.
    Poisoned,
}

struct State<T> {
    value: T,
    needs_recovery: bool,
}

/// Serializes complete filesystem operations, not individual device callbacks.
///
/// All access to the filesystem, including caches and open handles, must be
/// coordinated through the same instance. External aliases, device handles,
/// other processes, and callbacks which re-enter this lock are not supported.
/// A callback error blocks further operations until `recover` succeeds; a panic
/// permanently poisons the wrapper. The caller must implement appropriate
/// remount/recovery inside `recover`, including rebuilding caches and handles.
pub struct Synchronized<T> {
    state: Mutex<State<T>>,
}

impl<T> Synchronized<T> {
    pub fn new(value: T) -> Self {
        Self {
            state: Mutex::new(State {
                value,
                needs_recovery: false,
            }),
        }
    }

    /// Run one complete serialized operation. Even an ordinary filesystem
    /// error conservatively requires recovery before any subsequent access.
    pub fn with<R>(
        &self,
        operation: impl FnOnce(&mut T) -> crate::types::Result<R>,
    ) -> core::result::Result<R, AccessError> {
        let mut state = self.state.lock().map_err(|_| AccessError::Poisoned)?;
        if state.needs_recovery {
            return Err(AccessError::NeedsRecovery);
        }
        state.needs_recovery = true;
        let value = operation(&mut state.value).map_err(AccessError::Operation)?;
        state.needs_recovery = false;
        Ok(value)
    }

    /// Rebuild the protected state after a failed operation. A failed recovery
    /// leaves access blocked. This does not clear a panic-poisoned lock.
    pub fn recover<R>(
        &self,
        recovery: impl FnOnce(&mut T) -> crate::types::Result<R>,
    ) -> core::result::Result<R, AccessError> {
        let mut state = self.state.lock().map_err(|_| AccessError::Poisoned)?;
        state.needs_recovery = true;
        let value = recovery(&mut state.value).map_err(AccessError::Operation)?;
        state.needs_recovery = false;
        Ok(value)
    }
}
