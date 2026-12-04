# Content and save services: research and plan (#135)

This plan was written before any runtime change for #135. It records what the
public sources say about the console's content and save-data services, which
of them the target title's static imports need, which ones this change
implements, and why the rest stay refused. Exact identities, call-site counts
and reachability of the target title are kept in an ignored local record.

## Inputs and method

- **Static closure.** The private matrix from #128 lists every unresolved
  import of the admitted three-input profile. The content and save rows fall
  into seven families: application content (parameters, add-on and temporary
  data), streaming install (PlayGo), save data with mounts and transactions,
  save-data memory, save-data dialogs, content export/search/delete, and
  entitlement queries.
- **Reach.** Which of these calls the target title reaches, and from where,
  is recorded only in the ignored local record. Static reach is a lead;
  L2/L4 launch attempts establish what actually runs.
- **Content metadata.** The supplied inputs hold no application parameter
  file and no streaming-install chunk table. Values that a console reads from
  those files therefore have no lawful source in this profile.
- **Sources.** Two independent public implementations were compared call by
  call: the upstream KytyPS5 tree that is part of this repository's ancestry
  (GPL-2.0) and the shadPS4 emulator's save-data library. Public SDK stub
  lists give names only. Neither source cites hardware tests; where they
  agree the behavior is adopted, where they disagree the sub-path is refused.

## What the sources agree on (save-data memory)

Save-data memory is a small per-user, per-slot byte area that the console
persists for the application. Both sources agree on:

| Record | Layout (bytes) |
| --- | --- |
| Setup | option u32 @0, user id i32 @4, memory size u64 @8, icon memory size u64 @16, initial parameter pointer @24, initial icon pointer @32, slot id u32 @40, reserved to 64 |
| Setup result | existing memory size u64 @0, reserved to 24 |
| Get | user id i32 @0, data pointer @8, parameter pointer @16, icon pointer @24, slot id u32 @32, reserved to 64 |
| Set | user id i32 @0, data pointer @8, parameter pointer @16, icon pointer @24, data count u32 @32, slot id u32 @36, reserved (the sources disagree on its length; it is never read) |
| Data | buffer pointer @0, buffer size u64 @8, offset i64 @16, reserved to 64 |
| Parameter | title 128, subtitle 128, detail 1024, user parameter u32 @1280, mtime i64 @1288, reserved to 1328 |
| Icon | buffer pointer @0, buffer size @8, data size @16, reserved to 56 |

- Result codes are the save-data library's `0x809F00xx` values: parameter
  `0x809F0000`, not initialized `0x809F0001`, busy `0x809F0003`, broken
  `0x809F000F`, invalid login user `0x809F0011`, memory not ready
  `0x809F0012`, internal `0x809F000B`.
- Initialization takes a parameter pointer it does not interpret and answers
  0.
- A null setup, get or set record is the parameter error.
- Get or set before a successful setup of that user and slot is *memory not
  ready*.
- Setup reports the size of previously stored data as the existing memory
  size (0 when nothing is stored). Stored bytes past the stored size read as
  zero.
- Set copies each data range at its offset and persists synchronously before
  returning. A data count of 0 with a data pointer means one range.
- Option bit 0 keeps a parameter record with the data, bit 1 asks for double
  buffering. One source counts a double-buffered slot twice towards a total
  memory limit; neither gives it another guest-visible effect.

## Where the sources disagree (refused here)

Each of these ends the session with `UnsupportedProfile` instead of a guessed
code: a fifth prepared slot or a total prepared size above 32 MiB (one source
answers a limitation error, the other has no limit); calls before
initialization; terminate while not initialized; a second
setup of a live slot; slot ids above 3; memory size 0 or above 32 MiB;
negative user ids; option bits other than the two above; a parameter pointer
without option bit 0; a non-null icon pointer on get or set; data ranges out
of bounds or with null buffers; data counts above 5 or a null data pointer
with a nonzero count; a parameter read when no parameter is known; a get or
set of a slot set up before a terminate and re-initialize; stored data larger
than the requested memory size (truncating it would lose data).

## Durable storage on the PC

The console's own storage format is not reproduced. Each slot is one host
file under an **explicit profile directory** given by the host, never by the
guest: `<profile>/save-memory/user-<id>/slot-<n>.nwsm`. No guest bytes form a
host path.

- **Container.** A fixed header (magic, version, data length, parameter
  present flag), the 1,328-byte parameter record, the data, and a CRC-32 of
  everything before it. A file with a wrong magic, version, length or
  checksum is *broken*: setup answers `0x809F000F` and the file is left
  untouched for recovery.
- **Atomic commit.** A set first validates every range and builds the
  complete new image in host memory. It then writes a temporary file in the
  same directory, flushes it to stable storage, renames it over the old file
  and, on Unix, flushes the directory. The live state changes only after the
  rename succeeded. A crash or host error at any point leaves either the old
  or the new complete file. A host I/O error ends the session with
  `Error::Host`; no success or console code is invented for it. On Unix the
  directories a first commit creates are flushed into their parents too.
- **No silent loss.** Setup never truncates stored data. A broken file is
  never overwritten by the provider.
- **Modification time.** The parameter's mtime is the host commit time in
  Unix seconds, as in the source that sets it.
- **Exclusive use.** One dispatcher owns a profile directory at a time; the
  directory is the host's responsibility, like other explicit inputs.

## Families left refused, with reasons

- **Save-data mounts, transactions, commit, delete, search and parameters.**
  Mounted saves are written through the kernel file services, which are
  read-only manifest mounts today; writable file services are #132's scope.
  A mount that succeeds while the files under it cannot be written would be a
  fake success. These stay refused until a writable, canonical file service
  exists; the PS5 transaction model (prepare/commit) then maps onto the same
  temporary-file-and-rename commit used here.
- **Application content parameters and add-on/temporary data.** Values come
  from the package's parameter file, which the inputs do not contain. A
  configured value would be fabricated content.
- **Streaming install.** Chunk ids and loci come from the package's chunk
  table, which the inputs do not contain. The sources disagree on the answer
  without one (one refuses to open, one fabricates a large chunk count).
- **Save-data dialogs, content export/search/delete, entitlement queries.**
  System UI and store state; no qualified offline model yet. Entitlements
  belong with the network family's deferred scopes.

## Implementation steps

1. `nw_exec::services::save_data`: a `SaveMemory` provider with the five
   services `SaveDataInitialize`, `SaveDataTerminate`, `SaveDataMemorySetup`,
   `SaveDataMemoryGet`, `SaveDataMemorySet`, one family (shared state), in a
   separate `Service::SAVE_DATA` list like `Service::NETWORK`.
2. A host `SaveStore` over the explicit profile directory with the container
   and atomic commit above. `Dispatcher::install_save_store` attaches it;
   without one every save-data memory call ends the session.
3. Guest records are read and written only through the canonical service
   access, so CPU and GPU aliases of the guest buffers observe one version.
   Outputs are written after every check, so a fault leaves no slot set up.
4. `startup-check` is unchanged in format: a private manifest naming the five
   services shows the change as fewer unresolved and more catalog-bound
   symbol requirements on the real inputs.
5. Authored tests for every check and code, guest faults, the container's
   corruption cases, crash windows of the commit, and three
   save/exit/relaunch/load cycles over a fresh dispatcher each time.

## What this does not establish

That the target title uses save-data memory before its first screen, accepts
the refusals above, or saves and loads progression correctly. Those are L2/L4
and #16 evidence.
