# Content and save services (#135)

This adds the first qualified save-data family to the service catalog and
dispatcher: save-data memory (`nw_exec::services::save_data`) over a durable
host store (`nw_exec::services::save_store`). Research, the two sources
compared and the reasons every other content and save family stays refused
are in [the plan](CONTENT_SAVE_SERVICES_PLAN.md). All tests are authored, with
synthetic keys and temporary profile directories.

This family does **not** show that the target title uses save-data memory,
accepts the refusals below, or saves and loads progression correctly. That is
L2/L4 and #16 evidence.

## Rules

- **Explicit storage.** Saves are written only to a store the host installed
  with `Dispatcher::install_save_store`, over a profile directory the host
  chose. Without one, a setup ends the session (`UnsupportedProfile`); no save
  ever reports success without durable storage. A second install is
  `Duplicate(0)`.
- **No guest-built paths.** A slot's file is
  `<profile>/save-memory/user-<id>/slot-<n>.nwsm`, from the checked user id
  and slot number only.
- **Canonical guest memory.** Records and buffers are read and written only
  through the service access of the sealed epoch, so every CPU or GPU alias
  of a guest buffer observes one ordered version. An empty range touches no
  guest page.
- **Console codes, never invented ones.** Results are the save-data
  library's 32-bit codes, sign-extended into RAX. Record pointers are
  declared as plain integers and each provider checks its own nulls.
- **First-stop refusals.** A sub-path where the two sources disagree ends the
  session with `UnsupportedProfile` (listed below).
- **Faults.** A non-null pointer that cannot be read or written ends the
  session with the memory error, as a native dereference would. Every check
  runs and every input is read before any output is written, and the setup
  result is written before the slot is recorded, so a fault never prepares a
  slot.
- **Host failures.** An I/O error from the store ends the session with
  `Error::Host`. An error before the rename leaves the previously committed
  file as the stored state; a failed directory flush after it leaves the new
  file in place, possibly not yet durable. The live slot is unchanged in both
  cases.
- No call blocks on guest time, waits or holds a wait token. A set performs
  its host write synchronously, as the console call does.

## Services

`Service::SAVE_DATA` lists five services, kept apart from `Service::ALL` like
`Service::NETWORK`. They share one initialization flag and slot table, so the
family must be bound whole, in one module/library/version scope
(`Ownership` otherwise). The manifest selects them by name.

| Service | Arguments | Result |
| --- | --- | --- |
| `SaveDataInitialize` | parameter (not interpreted) | 0; a repeat is not an error |
| `SaveDataTerminate` | none | 0; prepared slots become stale |
| `SaveDataMemorySetup` | setup record, result (may be null) | 0, `PARAMETER`, `BROKEN` |
| `SaveDataMemoryGet` | get record | 0, `PARAMETER`, `MEMORY_NOT_READY` |
| `SaveDataMemorySet` | set record | 0, `PARAMETER`, `MEMORY_NOT_READY` |

Codes: `PARAMETER` `0x809F0000`, `BROKEN` `0x809F000F`, `MEMORY_NOT_READY`
`0x809F0012`. Record layouts are in the plan.

## Behaviour

**Setup** `(record, result)`

1. Null record: `PARAMETER`.
2. The record's option, user id, memory size, initial parameter pointer and
   slot id are read (44 bytes); the icon fields are not.
3. Refused: option bits other than 0 (keep a parameter) and 1 (double
   buffering); a negative user id; a slot above 3; a size of 0 or above
   32 MiB; an initial parameter without option bit 0; a slot that is already
   prepared and not stale; a fifth prepared slot; a total prepared size
   above 32 MiB, a double-buffered slot counting twice; a 65th table entry
   (stale markers included).
4. The initial parameter, when given, is read (1,328 bytes).
5. The stored slot is loaded:
   - none: the data is `size` zero bytes and the parameter is the initial
     one with its mtime cleared, or unknown;
   - damaged: `BROKEN`; nothing is prepared and the file is not touched;
   - stored: the data is the stored bytes followed by zeros up to `size`,
     and the stored parameter. Stored data longer than `size` is refused,
     because truncating it would lose it.
6. A non-null result receives the stored data length as an 8-byte word (0
   when nothing was stored) followed by 16 zero reserved bytes. One source
   zeroes them, the other leaves them; zeroing is the chosen answer.
7. The slot is prepared. A stale slot of the same user and slot is replaced.

**Get** `(record)`

1. Null record: `PARAMETER`. The user id, data, parameter and icon pointers
   and the slot id are read (36 bytes).
2. Refused: a negative user id or a slot above 3.
3. A slot never prepared: `MEMORY_NOT_READY`. A stale slot is refused.
4. Refused: a non-null icon pointer; a non-null parameter pointer when the
   slot was set up without option bit 0 or its parameter is unknown.
5. A non-null data pointer names one range record `{ buffer, size, offset }`.
   A null buffer, a negative offset or a range past the slot's end is
   refused. The bytes are copied out, then the parameter.

**Set** `(record)`

1. Null record: `PARAMETER`. The user id, data, parameter and icon pointers,
   range count and slot id are read (40 bytes).
2. Identity as for get.
3. The range count, checked before the slot lookup: a data pointer with
   count 0 is one range; a null data pointer with a nonzero count or a count
   above 5 is refused. Then preparation as for get; then a non-null icon
   pointer or a parameter without option bit 0 is refused.
4. Every range record is read and checked before any byte changes. The new
   parameter, when given, is read.
5. No ranges and no parameter: 0, nothing is committed.
6. The complete new slot image is built aside: the current data with every
   range copied from guest memory in order (later ranges win where they
   overlap). A known parameter gets the host commit time (Unix seconds) as
   its mtime.
7. The image is committed durably (below). Only then does the live slot
   change. A failed commit ends the session with `Error::Host`.

**Terminate** marks every prepared slot stale, releases its data and
parameter, and clears the initialization flag. Stale slots no longer count
towards the limits. After a new initialization, a stale slot must be set up
again: the sources disagree on whether its old state is still visible.

**Refused before initialization:** setup, get, set and terminate.

## Durable store

Each slot is one Neonwake container file:

| Bytes | Field |
| --- | --- |
| 8 | magic `NWSAVEM\0` |
| 4 | version 1 |
| 4 | flags: bit 0 = a parameter is stored |
| 8 | data length, 1 to 32 MiB |
| 1,328 | parameter record (zero when bit 0 is clear) |
| data length | data |
| 4 | CRC-32 (IEEE) of everything before it |

- **Commit.** The image is written to `slot-<n>.nwsm.tmp` in the same
  directory, flushed with `sync_all`, renamed over the slot file and, on
  Unix, the slot's directory and its two parents are flushed (after every
  commit, since an earlier failed commit may have created them unflushed). A crash or host error before the rename
  leaves the old file; after it, the new one. A stale temporary file is
  replaced by the next commit and is never read.
- **Integrity.** A wrong magic, version, flag, length or checksum, a short or
  long file, or a file above the size bound loads as damaged. The provider
  refuses a damaged slot during setup; recovering it is the user's decision.
  The low-level `SaveStore::commit` is a replacement primitive whose caller
  must first accept the existing target through `load`. It does not repeat
  that check on each write.
- **Windows.** There is no portable directory flush. The data is flushed
  before the rename and NTFS journals the rename, but the rename itself may
  reach the disk after the call returns.
- **One owner.** One dispatcher should own a profile directory at a time.
  Concurrent processes on one profile are not coordinated.

## Costs

- Setup: O(n) for an n-byte stored file (one read, one CRC pass), plus the
  zero fill up to the slot size; one guest write of 24 bytes. The data is
  moved within the file image's allocation; growing it to the slot size may
  reallocate once, so the transient peak is at most twice the slot size.
- Get: O(r) for r bytes copied out; at most two small guest reads.
- Set: O(m + r) for an m-byte slot and r copied bytes, plus one CRC pass and
  one sequential write of the m-byte image, one flush and one rename. Host
  memory is the live slot plus one image copy during a set: at most
  2 × 32 MiB per set.
- Live state: at most four prepared slots totalling at most 32 MiB (a
  double-buffered slot counting twice), and at most 64 table entries. Slot
  lookup is a linear scan of at most 64 entries.

## Validation

Authored tests in `services/save_store_tests.rs` and
`services/save_data_tests.rs` run real participant threads over the
model-port coordinator.

- **Store:** CRC-32 check value; round trips with and without a parameter;
  the path layout; a missing or non-directory profile; empty and oversized
  images; one flipped byte in every container region, truncated, extended,
  empty and oversized files, and checksummed files with a wrong magic,
  version, flag or length all load damaged and stay byte-identical; a
  simulated crash mid-write and before the rename keeps the previous save for
  a fresh store, and the next commit replaces the stale temporary file; a
  crash before the first commit leaves no save.
- **Providers:** zero-filled fresh slots, overlapping ranges, the
  zero-count/one-range rule, empty ranges and no-op sets; parameter round
  trips with the cleared and stamped mtime; null records and unprepared
  slots; 27 refused sub-paths, each on a fresh session, committing nothing;
  a later invalid range commits nothing; no store means no successful
  setup; faulting records, results, parameters and buffers prepare and
  commit nothing; a damaged save answers `BROKEN` and is left untouched;
  stored data larger than the slot is not truncated; a host write failure
  ends the session and keeps the last save; the prepared-count and
  total-size limits with their accepted boundaries, a double-buffered slot
  counting twice; the 64-entry table cap with stale keys still replaced;
  terminate releasing slot memory, and a later setup reloading the slots; a no-op set committing nothing;
  five ranges in one set; faults on a second range record or source.
- **Relaunch:** three save/exit/relaunch/load cycles, each on a fresh
  dispatcher and session over the same profile, load exactly the previous
  cycle's data and the first cycle's parameter.
- **Catalog:** the whole family binds; any partial or split family refuses;
  the manifest selects the services by name.

See the pull request for compiled mutations, 100-repetition runs and the
private before/after counts on the real inputs.

## What is not proven

- No behavior is a hardware measurement. It is the agreement of two public
  implementations; their disagreements are refused.
- Save-data mounts, transaction resources, prepare/commit, delete, directory
  search, parameter and event queries, conversion, dialogs, application
  content parameters, add-on and temporary data, streaming install, content
  export/search/delete and entitlement queries are not bound. Their imports
  still block a strict link.
- Icons are not stored; get and set refuse icon pointers.
- Whether the target title reaches these services before its first screen,
  and whether its progression saves load correctly, is L2/L4 and #16
  evidence.
