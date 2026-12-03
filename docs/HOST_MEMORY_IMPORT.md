# Importing guest memory as GPU memory (#111, slice 3)

Evaluation of `VK_EXT_external_memory_host` for canonical guest backings, 3
December 2026. Serves the #111 per-frame translation budget, and through it the
frame-pacing gates of the [playability contract](PLAYABILITY.md). Authored byte
patterns only; no console data, title code or capture was used.

**Decision.** Keep the existing scheduler upload path. The corrected harness
compares fresh imports, one cached import in isolation, and staging with the
same authored bytes. On the measured discrete GPU, fresh imports add CPU cost
at large sizes, and direct reads become substantially slower than reading a
device-local copy. A cached import lowers repeated preparation cost but keeps
a mapped host window and consumes a device allocation for its lifetime. Revisit
after #13 adds a persistent staging ring and #111 identifies a meaningful upload
cost in frame workloads.

## What the specification requires

Sources: the [`VK_EXT_external_memory_host` appendix](https://registry.khronos.org/vulkan/specs/latest/man/html/VK_EXT_external_memory_host.html),
[`VkImportMemoryHostPointerInfoEXT`](https://docs.vulkan.org/refpages/latest/refpages/source/VkImportMemoryHostPointerInfoEXT.html),
[`VkMemoryAllocateInfo`](https://docs.vulkan.org/refpages/latest/refpages/source/VkMemoryAllocateInfo.html),
[`VkPhysicalDeviceExternalMemoryHostPropertiesEXT`](https://docs.vulkan.org/refpages/latest/refpages/source/VkPhysicalDeviceExternalMemoryHostPropertiesEXT.html)
and [external memory handle types](https://docs.vulkan.org/refpages/latest/refpages/source/VkExternalMemoryHandleTypeFlagBits.html).

- **Alignment.** `pHostPointer` must be a multiple of
  `minImportedHostPointerAlignment` (VUID-VkImportMemoryHostPointerInfoEXT-pHostPointer-01749).
  `allocationSize` must be an integer multiple of it as well
  (VUID-VkMemoryAllocateInfo-allocationSize-01745). The measured device reports
  4096. A canonical backing's OS window starts at the 64 KiB allocation granularity
  on Windows, or at the page on Linux, plus the offset of its range. A 4 KiB
  aligned backing offset therefore gives a 4 KiB aligned address.
- **Handle types.** Only `HOST_ALLOCATION_BIT_EXT` (ordinary host memory) and
  `HOST_MAPPED_FOREIGN_MEMORY_BIT_EXT` (host mappings of foreign device memory)
  are allowed (VUID-VkImportMemoryHostPointerInfoEXT-handleType-01748), and the
  type must be importable (VUID-VkImportMemoryHostPointerInfoEXT-handleType-01747).
  Guest backings are views of page-file sections and memfds. The specification
  does not promise that file-mapping views count as host allocations, but the
  measured driver accepts them as such, so the harness uses
  `HOST_ALLOCATION_BIT_EXT`. It
  checks `IMPORTABLE` with `vkGetPhysicalDeviceExternalBufferProperties` for a
  transfer-source buffer and rejects `DEDICATED_ONLY`, since
  VUID-VkMemoryAllocateInfo-pNext-02806 forbids dedicated allocations for host
  pointers. The import checks the created buffer's memory requirements too.
  A buffer bound to imported memory must name the handle type in
  `VkExternalMemoryBufferCreateInfo`.
- **Memory types.** `memoryTypeIndex` must be one that
  `vkGetMemoryHostPointerPropertiesEXT` returned for the pointer
  (VUID-VkMemoryAllocateInfo-memoryTypeIndex-01744). The specification does not
  promise coherence or device locality. The measured allocation type is
  `HOST_VISIBLE | HOST_COHERENT` (0x6), with neither the cached nor device-local
  flag. The report uses the allocated type, selected from the intersection of
  the pointer and buffer memory-type masks.
- **Lifetime.** "Whether device memory objects imported from a host pointer hold
  a reference to their payload memory is undefined", so "the application must ensure
  that the imported memory range remains valid and accessible for the lifetime of
  the imported memory object". The host mapping must therefore outlive
  `vkFreeMemory`. On import failure, the primitive destroys newly created
  Vulkan objects before returning. A successful import holds the read
  reservation until retirement, or retains it with the allocation when
  completion is unknown.
- **Synchronization.** The host may keep using the pointer, but "it is the
  application's responsibility to synchronize device and non-device access to
  the payload". Nothing in Vulkan stops a CPU write from tearing a GPU read.
- **Measured driver restriction.** The NVIDIA driver (621.24, Windows) fails
  `vkAllocateMemory` with `ERROR_OUT_OF_DEVICE_MEMORY` when the window is mapped
  read-only. It succeeds when the same window is mapped read-write. The window is
  therefore read-write at the OS level. Safe code has no way to write through it,
  and the device buffer has transfer-source usage only.

## How an import fits the memory contract

`nw_memory::CpuLease::host_import(range, alignment, expected_version)` is the only
way to get an address. It maps `nw_host::HostWindow`, an OS window of its own.
The rules below enforce the contract.

| Memory-contract rule | What the import does | Test |
| --- | --- | --- |
| Never let the device read unpublished bytes | Takes its own read reservation on the backing. A pending publication makes the backing busy, so no import starts while one exists, and none can begin while the import lives | `a_host_import_excludes_every_change_until_it_drops` |
| Versions | Fails with `Conflict` unless the backing's version is the one admission validated. The reservation keeps that version fixed until the import drops | `host_imports_cover_only_aligned_windows_inside_the_leased_mapping` |
| Leases | Only a read lease can import. The import keeps excluding writers after its lease drops, so it can outlive the batch's lease | `a_host_import_excludes_every_change_until_it_drops`, `host_imports_cover_only_aligned_windows_inside_the_leased_mapping` |
| Aliases | The window is the range widened to the alignment, and must lie inside the leased mapping's part of the backing. Otherwise the result is `OutOfBounds`, and the caller uses the upload path. The device is never given bytes outside the leased mapping | `…inside_the_leased_mapping` |
| Unmap, protect, free, shutdown | All return Busy (free returns `BackingInUse`) while the import lives, so an import never outlives an unmap or a protection change | `a_host_import_excludes_every_change_until_it_drops` |
| Protection `None` | Rejected with `Permission` | `…inside_the_leased_mapping` |
| Retirement | Owners must free the device memory first (batch retirement after the completion token), then drop the import. After unknown completion, both are retained, as the scheduler already retains leases | `failed_import_rolls_back_buffer_and_memory_before_releasing_its_window` and harness retirement |
| Waking | Dropping the import releases its reservation and wakes the next waiter | `dropping_a_host_import_wakes_a_waiting_writer` |
| Model backend, OS failure | `InvalidOperation` or `Host`, and the reservation is released | `failed_host_imports_release_their_reservation` |

Lock order is unchanged. The import takes only the backing's access lock, never
the address-space lock, and maps the window after releasing it. It is O(1)
apart from the OS mapping, and allocates nothing.

## Measurements

Harness: `crates/nw-vulkan/src/host_import/tests.rs`, run with

```powershell
$env:VK_LAYER_PATH = Join-Path $env:VULKAN_SDK "Bin"
$env:VK_LOADER_LAYERS_DISABLE = "~implicit~"
cargo test -p nw-vulkan --release --locked --lib host_import -- --include-ignored --nocapture --test-threads=1
```

The harness runs on every device. A device without the extension or a usable
profile is skipped with a typed reason (`Skip::NoDevice`, `Skip::Unsupported`).
The test requires at least one device to finish both passes, and a device
measured without validation must also pass with validation. Each device runs twice. The first pass is under core and
synchronization validation and asserts identical bytes on every path and zero
messages. The second pass runs without the layer, which inflates CPU times. Each
row is the median of 20 iterations, after 4 warm-up iterations. Every iteration
makes `len` bytes, starting 256 bytes into a 64 KiB-aligned guest mapping,
available for device reads by one path. The device then reads them four times with
`vkCmdCopyBuffer` into a device-local buffer, timed with timestamps. The last copy
is read back and compared with the authored pattern.

- **Upload:** what the scheduler does today. The lease is read into a vector,
  a new staging buffer is filled and flushed, and the device copies it into a
  new device-local buffer.
- **ImportCopy:** a per-batch import, copied by the device into a new
  device-local buffer. No CPU copy.
- **ImportDirect:** a per-batch import that the device reads in place on every
  read.
- **CachedImportCopy:** ImportCopy with the import made once. This is the best
  case for a cache of imports. The harness imports only during this path's
  own samples, avoiding concurrent imports of the same host pages that can
  fail or affect measurements on some implementations.
- **PersistentStaging:** Upload into one staging buffer that is reused. This is
  the best case for a staging ring (#13).

Preparation covers taking the lease and preparing a device source. Teardown
covers retiring the batch and releasing the lease and import. The
`resident_us` column times the device copy into device-local memory, or the
empty timestamp interval for direct reads. It does not measure physical
residency. The report also
counts CPU copy bytes and logical bytes the device reads from host-backed
memory. The latter is `len` for the one staging or import copy and `4 * len`
for direct import reads. These counts do not measure physical PCIe traffic.

### Windows x64, NVIDIA GeForce RTX 5090

Corrected harness at `b3c199b5`, Rust 1.98.1 release, driver 617.42
(Vulkan 1.4.351). Preparation and later-read medians in µs, from the pass with
validation disabled for timing. The preceding execution with core and
synchronization validation verified all five paths at each size byte-for-byte,
with zero validation messages including teardown. Fault injection before
allocation and before binding also passed on this device. Earlier device
timings from the overlapping-import harness are excluded.

| Class | Bytes | Upload | ImportCopy | ImportDirect | CachedImportCopy | PersistentStaging | Later read, device-local / direct |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| constant | 256 | 201.6 | 172.5 | 92.6 | 119.3 | 119.2 | 0.8 / 1.1 |
| constant | 4,096 | 271.3 | 188.5 | 99.0 | 114.1 | 113.5 | 0.8 / 1.3 |
| index | 65,536 | 183.7 | 200.1 | 101.4 | 112.1 | 113.8 | 1.6 / 2.5 |
| vertex | 1,048,576 | 394.1 | 403.7 | 288.2 | 111.9 | 313.7 | 4.1 / 22.5 |
| vertex | 8,388,608 | 1880.1 | 2070.1 | 1953.3 | 171.0 | 1397.1 | 16.4 / 167.3 |

At 8 MiB, fresh import and copy prepared in 2.07 ms and retired in 1.32 ms,
compared with 1.88 ms and 1.08 ms for Upload. Reusing an import brought
preparation down to 171 µs, excluding initial setup and final cleanup. Direct
reads took about 5.5 times as long at 1 MiB and 10 times as long at 8 MiB as
reads from the device-local copy. Smaller batches have variable allocation
costs. The harness does not isolate OS mapping and Vulkan pinning time.

A runtime cache would need invalidation on mapping and generation changes,
per-use ownership against CPU writes, and a bound on live host windows and
Vulkan allocations. The measurement holds a single read reservation across
its cached samples and makes no guest writes during those samples.

## Limits

- The corrected measurements cover one discrete GPU on Windows. Integrated
  GPUs, Linux memfd windows, other vendors and target-title buffers remain
  unmeasured with this harness revision.
- The timings are for synchronous per-iteration submissions and fresh
  allocations, the same shape as the scheduler's per-batch resources today.
  They are not steady-state frame numbers. #111's counters and replays own
  those.
- The upload path's cost here is a per-batch property of the current scheduler,
  not a budget. Allocation reuse is #13's work.
- The harness is the only caller of `Gpu::import`. The scheduler does not
  enable the extension or import guest buffers. A hardware test
  asserts that `AllocationUsage::imported_bytes` stays zero; that is a tripwire
  for anyone who wires an import in, not separate evidence.
