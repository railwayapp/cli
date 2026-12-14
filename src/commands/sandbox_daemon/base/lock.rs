//! Taking a lock whose last holder panicked.

use std::sync::{Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// A lock taken even when a thread panicked while holding it. The engine's locks guard records (maps, flags, the
/// latest answer) that are whole after every single write, so what a panicking holder left is still a record to read
/// and to replace; refusing it would turn one failed request into every later one failing too.
pub trait LockAnyway<T: ?Sized> {
    /// The guard, poisoned or not.
    fn lock_anyway(&self) -> MutexGuard<'_, T>;
}

impl<T: ?Sized> LockAnyway<T> for Mutex<T> {
    fn lock_anyway(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// [`LockAnyway`] for a reader-writer lock.
pub trait RwLockAnyway<T: ?Sized> {
    /// The read guard, poisoned or not.
    fn read_anyway(&self) -> RwLockReadGuard<'_, T>;
    /// The write guard, poisoned or not.
    fn write_anyway(&self) -> RwLockWriteGuard<'_, T>;
}

impl<T: ?Sized> RwLockAnyway<T> for RwLock<T> {
    fn read_anyway(&self) -> RwLockReadGuard<'_, T> {
        self.read().unwrap_or_else(PoisonError::into_inner)
    }
    fn write_anyway(&self) -> RwLockWriteGuard<'_, T> {
        self.write().unwrap_or_else(PoisonError::into_inner)
    }
}
