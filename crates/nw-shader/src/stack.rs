// SPDX-License-Identifier: GPL-2.0-only

//! Runs recursive work on a large stack.

/// Runs `f` on a thread with a 1 GiB stack. That only reserves address space:
/// the OS backs the pages that are used. The compiler and the resource
/// planner recurse along chains of values. The instruction and block limits
/// bound their length, but long ones don't fit on an ordinary stack.
pub(crate) fn with_large_stack<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(1 << 30)
            .spawn_scoped(scope, f)
            .expect("spawn a thread with a large stack")
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}
