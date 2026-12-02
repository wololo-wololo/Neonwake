// SPDX-License-Identifier: GPL-2.0-only

//! Runs recursive work on a large stack.

use std::cell::Cell;

thread_local! {
    /// This thread was started by [`with_large_stack`].
    static LARGE: Cell<bool> = const { Cell::new(false) };
}

/// A thread with a large stack couldn't be started, for example because
/// address space is limited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NoLargeStack;

/// Runs `f` on a thread with a 1 GiB stack, or directly if this thread
/// already has one. That only reserves address space: the OS backs the
/// pages that are used. The compiler and the resource planner recurse along
/// chains of values. The instruction and block limits bound their length,
/// but long ones don't fit on an ordinary stack. Nested calls share the
/// stack of the outermost one.
pub(crate) fn with_large_stack<T: Send>(f: impl FnOnce() -> T + Send) -> Result<T, NoLargeStack> {
    if LARGE.get() {
        return Ok(f());
    }
    std::thread::scope(|scope| {
        let thread = std::thread::Builder::new()
            .stack_size(1 << 30)
            .spawn_scoped(scope, || {
                LARGE.set(true);
                f()
            })
            .map_err(|_| NoLargeStack)?;
        Ok(thread
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
    })
}
