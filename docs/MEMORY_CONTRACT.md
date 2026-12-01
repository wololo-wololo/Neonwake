# CPU memory contract (issue #18, first implementation)

The remaining implementation is specified in the
[detailed issue #18 plan](ISSUE_18_IMPLEMENTATION_PLAN.md). That plan describes future
work; this document describes the current implementation.

`nw-memory` is a standalone, dependency-free CPU model shared by future replay and
loader consumers. It does not depend on either consumer or Vulkan. It is not yet a
guest address-space implementation backed by OS virtual memory.

Backings own zero-initialized bytes and monotonically allocated identities. Multiple
nonoverlapping guest mappings may reference overlapping offsets in one backing.
IDs and mapping generations are process-local and unique across service instances;
captures must reconstruct them rather than serialize these opaque handles.
Mappings carry non-reused generation tokens; stale handles cannot access, protect
or unmap replacement mappings. Address arithmetic, backing extents, capacity and
permissions are checked before mutation. Zero-length ranges/accesses are rejected.
Access crossing a mapping boundary is rejected, even when adjacent views exist.

A CPU lease holds the memory service's single mutex for a whole transaction. Reads
and writes copy bytes; no borrowed slice or host pointer escapes. Aliases therefore
observe the same bytes and backing content generation. Failed writes leave both
unchanged. Unmap, protect and free wait until leases are dropped. Free rejects a
backing while any mapping references it. A poisoned lock returns an explicit error.

Lock rule: never call the memory service again, wait on another service, invoke a
callback, or perform GPU work while holding a CPU lease. Release the lease before
any external operation. This intentionally conservative model serializes all CPU
transactions. Content versions currently cover the entire backing, not dirty byte
intervals; this is conservative invalidation, not GPU residency tracking.

Remaining work for #18: narrow `nw-host` OS mapping/protection layer; live guest
access and fault handoff; asynchronous publication/retirement leases; thread/TLS,
event/mutex/time/filesystem service semantics and shutdown/error tests; integration
with #3's replay fixture contract. Fault handlers must never enter this mutex-based
service directly. Do not expose these Vec backings to a guest CPU or Vulkan and
assume the CPU lease makes external access safe.

Validation: `cargo test --workspace --locked`. Memory tests cover alias visibility,
partial writes, permissions, capacity, overflow, overlap, stale mapping/allocation
reuse and concurrent read-modify-write transactions. These are CPU contract tests;
they do not establish native guest execution, OS page protection or GPU coherence.
