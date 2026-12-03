# Importing guest memory as GPU memory (#111, slice 3)

Evaluation of `VK_EXT_external_memory_host` for canonical guest backings, 3
December 2026. Serves the #111 per-frame translation budget, and through it the
frame-pacing gates of the [playability contract](PLAYABILITY.md). Authored byte
patterns only; no console data, title code or capture was used.

**Decision: guest buffers are not imported, for any buffer class (constants,
index or vertex data); every read-only group keeps the existing upload path —
because per-batch imports, the only form that keeps the lease and retirement
rules below, cost no less CPU time than uploading up to 64 KiB and more at
8 MiB (each import maps a fresh window and the driver pins it). Reading
imported memory directly sends every GPU read across the bus: 12x slower at
1 MiB and 18x at 8 MiB on the measured discrete GPU.** The measurement harness and the lifetime-checked
import primitive stay, so the decision can be measured again. The trigger is
after #13 adds a persistent staging ring and #111's counters show that upload
CPU time matters in real frames.

## What the specification requires

Sources: the [`VK_EXT_external_memory_host` appendix](https://registry.khronos.org/vulkan/specs/latest/man/html/VK_EXT_external_memory_host.html),
[`VkImportMemoryHostPointerInfoEXT`](https://docs.vulkan.org/refpages/latest/refpages/source/VkImportMemoryHostPointerInfoEXT.html),
[`VkMemoryAllocateInfo`](https://docs.vulkan.org/refpages/latest/refpages/source/VkMemoryAllocateInfo.html),
[`VkPhysicalDeviceExternalMemoryHostPropertiesEXT`](https://docs.vulkan.org/refpages/latest/refpages/source/VkPhysicalDeviceExternalMemoryHostPropertiesEXT.html)
and [external memory handle types](https://docs.vulkan.org/refpages/latest/refpages/source/VkExternalMemoryHandleTypeFlagBits.html).

- **Alignment.** `pHostPointer` must be a multiple of
  `minImportedHostPointerAlignment` (VUID-VkImportMemoryHostPointerInfoEXT-pHostPointer-01749).
  `allocationSize` must be an integer multiple of it as well
  (VUID-VkMemoryAllocateInfo-allocationSize-01745). Both measured devices report
  4096. A canonical backing's OS window starts at the 64 KiB allocation granularity
  on Windows, or at the page on Linux, plus the offset of its range. A 4 KiB
  aligned backing offset therefore gives a 4 KiB aligned address.
- **Handle types.** Only `HOST_ALLOCATION_BIT_EXT` (ordinary host memory) and
  `HOST_MAPPED_FOREIGN_MEMORY_BIT_EXT` (host mappings of foreign device memory)
  are allowed (VUID-VkImportMemoryHostPointerInfoEXT-handleType-01748), and the
  type must be importable (VUID-VkImportMemoryHostPointerInfoEXT-handleType-01747).
  Guest backings are views of page-file sections and memfds. The specification
  does not promise that file-mapping views count as host allocations, but both
  measured drivers accept them as such, so the harness uses
  `HOST_ALLOCATION_BIT_EXT`. It
  checks `IMPORTABLE` with `vkGetPhysicalDeviceExternalBufferProperties` for a
  transfer-source buffer. A buffer bound to imported memory must name the handle
  type in `VkExternalMemoryBufferCreateInfo`.
- **Memory types.** `memoryTypeIndex` must be one that
  `vkGetMemoryHostPointerPropertiesEXT` returned for the pointer
  (VUID-VkMemoryAllocateInfo-memoryTypeIndex-01744). The specification does not
  promise coherence or device locality. Both measured devices report a type that
  is `HOST_VISIBLE | HOST_COHERENT` (0x6): not cached, not device-local. The
  device reads it over the bus.
- **Lifetime.** "Whether device memory objects imported from a host pointer hold
  a reference to their payload memory is undefined", so "the application must ensure
  that the imported memory range remains valid and accessible for the lifetime of
  the imported memory object". The host mapping must therefore outlive
  `vkFreeMemory`, not just the last submission.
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
| Retirement | Owners must free the device memory first (batch retirement after the completion token), then drop the import. After unknown completion, both are leaked, as the scheduler already leaks leases | harness (`retire`, then `drop`) |
| Waking | Dropping the import releases its reservation and wakes the next waiter | `dropping_a_host_import_wakes_a_waiting_writer` |
| Model backend, OS failure | `InvalidOperation` or `Host`, and the reservation is released | `failed_host_imports_release_their_reservation` |

Lock order is unchanged. The import takes only the backing's access lock, never
the address-space lock, and maps the window after releasing it. It is O(1)
apart from the OS mapping, and allocates nothing.

## Measurements

Harness: `crates/nw-vulkan/src/host_import/tests.rs`, run with

```powershell
$env:VK_LAYER_PATH = Join-Path $env:VULKAN_SDK "Bin"
cargo test -p nw-vulkan --release --locked host_import -- --include-ignored --nocapture
```

The harness runs on every device. A device without the extension or a usable
profile is skipped with a typed reason (`Skip::NoDevice`, `Skip::Unsupported`).
A skip prints that reason and is not evidence; a run where every device is
skipped still reports ok, so read the printed lines. A device measured without
validation but not with it fails the test. Each device runs twice. The first pass is under core and
synchronization validation and asserts identical bytes on every path and zero
messages. The second pass runs without the layer, which inflates CPU times. Each
row is the median of 20 iterations, after 4 warm-up iterations. Every iteration
makes `len` bytes, starting 256 bytes into a 64 KiB-aligned guest mapping,
resident by one path. The device then reads them four times with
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
  case for a cache of imports, which was not built.
- **PersistentStaging:** Upload into one staging buffer that is reused. This is
  the best case for a staging ring (#13).

"Prepare" is CPU time from taking the lease to having a device source.
"Teardown" covers freeing the batch's objects and dropping the import and lease.
"Resident" is the device time to make the source resident (0.1 µs when there is
nothing to copy). The read times are each device read of the source. CPU copy
bytes are bytes the CPU copies. Bus bytes are bytes the device moves across PCIe
over the four reads.

### NVIDIA GeForce RTX 4070 Ti SUPER, driver 621.24, Vulkan 1.4.357, no validation

As reported by `nvidia-smi` and the Vulkan properties: NVIDIA GeForce RTX
4070 Ti SUPER (PCI ID 10de:2705), driver 621.24, on Windows 11 x64. Rust
1.98.1, release build.

| Class | Bytes | Path | Prepare µs | Teardown µs | Resident µs | First read µs | Later read µs | CPU copy bytes | Bus bytes |
| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| constant | 256 | CachedImportCopy | 105.2 | 469.5 | 0.8 | 0.8 | 0.8 | 0 | 256 |
| constant | 256 | Upload | 127.7 | 572.3 | 0.9 | 1.1 | 0.8 | 512 | 256 |
| constant | 256 | ImportCopy | 136.3 | 545.7 | 0.7 | 1.0 | 0.8 | 0 | 256 |
| constant | 256 | ImportDirect | 64.1 | 352.3 | 0.1 | 0.7 | 1.2 | 0 | 1,024 |
| constant | 256 | PersistentStaging | 84.8 | 474.5 | 0.9 | 1.1 | 0.8 | 512 | 256 |
| constant | 4,096 | CachedImportCopy | 83.8 | 417.1 | 0.8 | 1.1 | 0.9 | 0 | 4,096 |
| constant | 4,096 | Upload | 574.2 | 518.2 | 1.0 | 1.2 | 0.9 | 8,192 | 4,096 |
| constant | 4,096 | ImportCopy | 132.0 | 511.4 | 0.8 | 1.1 | 0.9 | 0 | 4,096 |
| constant | 4,096 | ImportDirect | 68.6 | 354.0 | 0.1 | 0.8 | 1.3 | 0 | 16,384 |
| constant | 4,096 | PersistentStaging | 71.0 | 384.7 | 1.1 | 0.9 | 0.9 | 8,192 | 4,096 |
| index | 65,536 | CachedImportCopy | 79.8 | 420.5 | 3.0 | 2.2 | 2.0 | 0 | 65,536 |
| index | 65,536 | Upload | 129.9 | 496.7 | 3.3 | 2.3 | 2.0 | 131,072 | 65,536 |
| index | 65,536 | ImportCopy | 166.3 | 521.0 | 3.0 | 2.2 | 2.0 | 0 | 65,536 |
| index | 65,536 | ImportDirect | 86.6 | 375.1 | 0.1 | 3.0 | 3.6 | 0 | 262,144 |
| index | 65,536 | PersistentStaging | 114.8 | 447.6 | 3.3 | 2.3 | 2.0 | 131,072 | 65,536 |
| vertex | 1,048,576 | CachedImportCopy | 89.5 | 568.0 | 41.9 | 3.3 | 3.4 | 0 | 1,048,576 |
| vertex | 1,048,576 | Upload | 409.1 | 663.0 | 42.0 | 3.1 | 3.4 | 2,097,152 | 1,048,576 |
| vertex | 1,048,576 | ImportCopy | 445.5 | 641.6 | 42.2 | 3.5 | 3.4 | 0 | 1,048,576 |
| vertex | 1,048,576 | ImportDirect | 367.2 | 456.3 | 0.1 | 42.1 | 40.7 | 0 | 4,194,304 |
| vertex | 1,048,576 | PersistentStaging | 373.5 | 609.1 | 42.1 | 3.1 | 3.4 | 2,097,152 | 1,048,576 |
| vertex | 8,388,608 | CachedImportCopy | 145.7 | 793.4 | 315.0 | 17.6 | 17.4 | 0 | 8,388,608 |
| vertex | 8,388,608 | Upload | 1,946.0 | 1,118.4 | 315.5 | 17.6 | 17.4 | 16,777,216 | 8,388,608 |
| vertex | 8,388,608 | ImportCopy | 2,220.6 | 1,389.4 | 316.0 | 17.6 | 17.5 | 0 | 8,388,608 |
| vertex | 8,388,608 | ImportDirect | 1,888.9 | 1,072.4 | 0.1 | 315.7 | 313.7 | 0 | 33,554,432 |
| vertex | 8,388,608 | PersistentStaging | 1,641.4 | 854.3 | 315.3 | 17.6 | 17.5 | 16,777,216 | 8,388,608 |

All rows come from one run. The 574 µs Upload at 4 KiB is an outlier; other
runs measured 126–147 µs. Measured run to run, an 8 MiB ImportCopy prepares in
2.2–3.4 ms and an 8 MiB Upload in 1.8–2.1 ms, with one noisy 5.0 ms outlier
for Upload. The validated
pass gives the same ordering. In one run, the path measured after three others
read 4x slower from device-local memory. When the paths were reordered, the
slowdown went away, so it was an effect of Windows residency, not of the path.

### AMD Radeon integrated GPU (1002:164e), driver 2.0.353, Vulkan 1.4.315, no validation

| Class | Bytes | Upload prepare µs | ImportCopy prepare µs | ImportDirect prepare µs | CachedImportCopy prepare µs | PersistentStaging prepare µs | Later read, VRAM / direct µs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| constant | 256 | 365.1 | 383.8 | 148.0 | 174.3 | 194.7 | 0.5 / 0.5 |
| index | 65,536 | 361.5 | 352.7 | 185.9 | 199.5 | 192.4 | 2.6 / 2.7 |
| vertex | 1,048,576 | 801.5 | 1,034.7 | 567.4 | 325.6 | 596.7 | 30.9 / 62.9 |
| vertex | 8,388,608 | 2,908.2 | 4,598.3 | 3,927.2 | 667.5 | 2,812.2 | 255.9 / 468.5 |

Validation reported zero messages on both devices. Every path returned the
authored bytes.

## Reading the numbers

- Per-batch CPU cost is mostly fixed allocation overhead, about 130 µs on
  NVIDIA, and not copying. Up to 64 KiB, the import's prepare time is no better
  than Upload's (128–166 µs against 128–130 µs, leaving out the 4 KiB
  outlier). ImportDirect looks cheaper only because it makes one
  allocation instead of two. Reading a host-visible staging buffer directly
  would save the same allocation without an import, and needs no alignment or
  pinning.
- At 8 MiB, a per-batch import is slower than uploading on both devices: 2.2 ms
  against 1.9 ms on NVIDIA, and 4.6 ms against 2.9 ms on the integrated GPU.
  On NVIDIA, freeing it costs more as well (1.4 ms against 1.1 ms). Mapping a
  fresh 8 MiB window and pinning its 2,048 pages costs more than two 8 MiB
  copies. The harness does not time those two steps separately.
- Direct reads cross the bus on every read. On NVIDIA they cost 315 µs against
  17.5 µs per 8 MiB read, 41 µs against 3.4 µs at 1 MiB, and 1.2–1.3 µs against
  0.8–0.9 µs for constants. Bus bytes grow with the number of reads, and a busy
  frame reads vertex data many times.
- A cached import would save the most CPU time at 8 MiB (146 µs against 1.6 ms for
  a persistent staging buffer). It would still need the device copy, and it
  needs things this branch does not add: a cache that unmap, protect, free and
  generation changes invalidate (nw-memory has no notification hook), a
  read-write OS window per cached range for its whole lifetime, a per-use read
  reservation that still blocks guest writes during the copy, and room within
  `maxMemoryAllocationCount`. Only large buffers that the CPU rewrites every
  frame would gain. Static vertex data needs no upload once #5/#6 key device
  copies by version, and GPU-written data is never uploaded.

## Limits

- The measurements are on one discrete and one integrated GPU on Windows. Other
  GPU models, Linux memfd windows, other vendors and real title buffers are
  unmeasured.
- The timings are for synchronous per-iteration submissions and fresh
  allocations, the same shape as the scheduler's per-batch resources today.
  They are not steady-state frame numbers. #111's counters and replays own
  those.
- The upload path's cost here is a per-batch property of the current scheduler,
  not a budget. Allocation reuse is #13's work.
- The Vulkan import code (`Gpu::import`) is compiled only for the harness. The
  scheduler never enables the extension and cannot call it. A hardware test
  asserts that `AllocationUsage::imported_bytes` stays zero; that is a tripwire
  for anyone who wires an import in, not separate evidence.
