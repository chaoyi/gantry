//! One control operation at a time. Read-only requests and watches do not take it.

use std::sync::{Arc, Mutex};

use crate::error::{GantryError, Result};

pub struct OpLock {
    inner: Mutex<Option<String>>,
}

impl OpLock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(None),
        })
    }

    pub fn current_op(&self) -> Option<String> {
        self.inner.lock().unwrap().clone()
    }

    /// The guard is owned, so the operation it admits can outlive the request.
    pub fn try_acquire(self: &Arc<Self>, op_name: &str) -> Result<OpGuard> {
        let mut lock = self.inner.lock().unwrap();
        if let Some(current) = lock.as_ref() {
            return Err(GantryError::Conflict(format!(
                "operation in progress: {current}"
            )));
        }
        *lock = Some(op_name.to_string());
        Ok(OpGuard {
            lock: Arc::clone(self),
        })
    }
}

pub struct OpGuard {
    lock: Arc<OpLock>,
}

impl Drop for OpGuard {
    fn drop(&mut self) {
        *self.lock.inner.lock().unwrap() = None;
    }
}
