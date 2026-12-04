# Windows diagnostic worker containment

`nw_host::worker::run_worker` runs one trusted Windows x64 diagnostic worker with
an absolute executable path, a separate `OsStr` argument vector, a wall deadline,
and a per-stream capture bound. Use the fixed installed worker executable.
Options for any diagnostic input are arguments to that worker. The caller
interprets the report and validates the worker's own output record.

`run_worker_with_memory` additionally sets the Job's per-process committed
memory limit (`JOB_OBJECT_LIMIT_PROCESS_MEMORY`); a zero limit is an input error.
`startup-run` uses it ([BOUNDED_STARTUP.md](BOUNDED_STARTUP.md)).

## Process ownership

The host creates an unnamed Job with an active-process limit of one and
kill-on-last-close. `CreateProcessW` uses `STARTUPINFOEXW` with the Job and an
explicit inherited standard-handle list. It starts the process suspended and
does not search for an executable through a shell. The command line is at most
32,767 UTF-16 units including the terminator. All argument units are preserved
through Windows quoting, including empty strings, whitespace and backslashes.
Embedded NUL or an overlong command line fails before process creation.

The supervisor checks Job membership and retains a process handle before it
resumes the primary thread. The startup and loader stages are subject to this
suspension. The Job-list attribute requires Windows 10 or Windows Server 2016
or later. A denied Job or nested-Job launch fails without an uncontained retry.
The trusted worker cannot take ownership of the Job handle through inheritance.
This process lifecycle boundary does not provide filesystem or network
isolation. [Process thread attributes](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-updateprocthreadattribute)
[Job limits](https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-jobobject_basic_limit_information)

`InitializeProcThreadAttributeList` reports the required buffer size before
initialization. Microsoft's process-start example uses the process heap for
this opaque storage, and `HeapAlloc` specifies 16-byte alignment on x64. The
Rust-owned `AlignedStorage` array matches that alignment and rounds its size up
to cover the reported bytes. It retains the buffer at a stable address through
attribute deletion. [Attribute list sizing](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-initializeprocthreadattributelist)
[Microsoft process-start example](https://learn.microsoft.com/en-us/windows/console/creating-a-pseudoconsole-session#preparing-for-creation-of-the-child-process)
[Heap alignment](https://learn.microsoft.com/en-us/windows/win32/api/heapapi/nf-heapapi-heapalloc#remarks)

## Output and terminal status

Each output uses a distinct local single-instance byte pipe. Only the reader is
nonblocking. The supervisor reads one chunk per stream per round and checks the
deadline between rounds. It retains at most the configured prefix on each pipe,
up to 1 MiB per stream. It continues reading and discarding data beyond that
bound. The report preserves the number of bytes discarded from each stream.
After exit, the final drain stops at pipe closure or after a separate 250 ms
limit. A surviving writer therefore cannot hold the supervisor in a read or a
reader-thread join. Incomplete streams remain distinguishable from closed
streams and read errors. [Named pipe wait modes](https://learn.microsoft.com/en-us/windows/win32/ipc/named-pipe-type-read-and-wait-modes)

The report records why observation stopped and whether a termination request
was needed or failed. The process handle must signal before the supervisor
claims an observed exit. `ExitObservation::Exited` carries the actual 32-bit
exit code, including a code numerically equal to `STILL_ACTIVE`. The additional
exit observation allowance after requesting termination is 2 seconds. Closing
the Job is the fallback when the termination request fails and also applies on
unwind. Wait errors, exit-code read failures, and unconfirmed exit stay visible.
Windows image creation, OS scheduling, and uncancellable I/O have no hard
real-time guarantee. [TerminateProcess](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-terminateprocess)

Treat the result as a completed worker protocol only after an ordinary exit,
expected status, and validation of the expected record. For a protocol carried
as a single stdout record, require closure and zero discarded stdout bytes.
This layer carries no guest progress, result classification or executable-file
admission policy. Authored probe modes keep their existing fatal exit codes.

## Costs and checks

For `A` encoded argument units, `C` bytes of retained capture per stream, `B`
drained bytes, and `R` polling rounds, the host work is O(A + B + R) and storage
is O(A + C) plus an 8 KiB scratch buffer and a fixed number of native objects.
The process tests drive both streams at 19 bytes, 1,024 bytes and 128 KiB per
stream, with exact prefix and discard checks. The hosts also exercise a
continuous producer at the deadline, a held writer, Job child refusal,
pre-resume failure, parent unwind, exit status, and distinct termination and
observation errors. All process inputs and outcomes in these tests are authored.
