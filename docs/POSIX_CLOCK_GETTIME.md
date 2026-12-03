# POSIX clock_gettime (#67)

`Service::PosixClockGettime` is an explicitly registered provider in the
checked Machine service driver. It admits a bounded FreeBSD amd64 POSIX
profile. The caller supplies the provider identity and guest clock state.
Console export qualification and relocation binding remain separate.
The provider uses the existing thread pool's declared errno address.

## ABI and admitted behavior

| Input | Guest result |
| --- | --- |
| ID 0 | Epoch wall time from the configured guest clock |
| ID 4 | Monotonic time from the same clock that drives guest waits |
| IDs 3 and 6 | `-1`, with errno 22 in the calling thread |
| Valid clock and invalid output range or null | `-1`, with errno 14 in the calling thread |

The clock ID and result are signed C `int` values. The output address is a
64-bit guest VA. Success returns 0 and writes a little-endian 16-byte
timespec with signed 64-bit seconds followed by signed 64-bit nanoseconds.
The normalized nanosecond field is below one billion. The provider checks
the clock before touching the destination and checks the full output span
before a single canonical copy. Success leaves errno alone unless the
caller directs the output at that storage. A guest error writes only the
four-byte errno value.

CPU-time, uptime, network and other clock IDs stop with
`UnsupportedProfile`. Reading wall time requires an explicit wall anchor.
Host clock errors, canonical ownership failures and a bad internal errno
address end the session through the driver. This provider reserves no
target-specific TCB offset and introduces no Sony-wrapper return encoding.

The ABI uses the FreeBSD amd64 record and clock-first copy order. Public PS5
payload results corroborate the admitted clock and invalid-ID behavior for
the observed environment. Retail module/version behavior remains unverified.
[Pinned FreeBSD record](https://github.com/freebsd/freebsd-src/blob/da6997b05390d57773aa1bd66993942438aa8258/sys/sys/_timespec.h#L46-L49)
[Pinned FreeBSD copy order](https://github.com/freebsd/freebsd-src/blob/da6997b05390d57773aa1bd66993942438aa8258/sys/kern/kern_time.c#L231-L240)
[Public PS5 payload observations](https://github.com/boykopovar/AnyPS5/issues/15725#issuecomment-6792175238)

## Checked linker catalog

The diagnostic linker accepts the registered POSIX clock as a complete
standalone catalog family. Its signature, scope and both versions still
match exactly. A module dependency requires explicit coverage. The authored
linker test verifies a logical service address and retained token without
starting the guest. The caller still supplies separately qualified provider
keys, and catalog acceptance alone provides no target-title boot evidence.

## Cost and acceptance

A call decodes two fixed-width arguments. A supported clock uses one clock
sample and a full-span check followed by one copy of 16 bytes. An argument
failure uses a thread lookup and one four-byte errno copy. With M mappings,
K mapped pieces of the output and T tracked threads, the inherited cost
includes O(log M + K log K) canonical copy bookkeeping and O(log T) errno
lookup where used. K is at most 16. Cross-mapping copies use O(K) temporary
storage in the canonical copy path. The provider stages one 16-byte stack
record. The existing session costs apply to each request and resume.

Authored scalar callers cover both checked translated and exact native
storage. Tests exercise one, eight and 64 calls with independent timespec
bytes, two-thread errno ownership, failure ordering, exact output and errno
write widths, and an output spanning two adjacent aliases. They also check
clock configuration and guard bytes where an output spans a hole. Guest
startup execution and title playability remain separate acceptance.

Windows source revision `015d057a` passed 941 tests in each profile, with
60 existing tests ignored. Two 100-process service sweeps passed 2,800
test executions. Nine compiled defects were caught at runtime revision
`9b944c6c`, whose clock sources and clock regressions match the tested
head. An initial sweep exposed a scheduling assumption in the inherited
wall-timeout test and is excluded from that count.
