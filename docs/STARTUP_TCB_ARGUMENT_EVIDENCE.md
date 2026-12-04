# Remaining thread-pointer and startup argument evidence

Research update for #66, 3 December 2026, against #113 (`3278163b`).
This is a documentation-only decision record. It does not install a console
profile, change execution, or establish target-title startup. Earlier parameter
and ownership work is described in [startup ABI research](STARTUP_ABI_RESEARCH.md)
and [companion initialization](COMPANION_STARTUP.md).

## What the bounded static trace establishes

A new bounded main-module trace finds loads through `FS:[0]` followed by
negative offsets from the loaded pointer. The observed displacement magnitudes
fit within the declared static TLS extent. This establishes a required access
shape for those instructions: the loaded word must identify the expected TLS
anchor. It does not measure a live FS base, prove that the loaded value equals
that base, or identify any positive-offset TCB fields.

The analysis uses checked initialized program ranges, independently compared
physical reads, and function boundaries checked against unwind records where
available, with separate bounded initializer prefixes where they are absent. It
follows bounded direct calls from startup roots and separately examines a
bounded set of FS-access candidates near startup. Linear decoding is not path
execution. Indirect calls and unvisited bodies remain explicit frontiers.
A short straight-line register-use analysis deliberately does not infer aliases
or cross-branch dataflow. No whole-image coverage or absence claim follows.
Detailed coordinates, counts, source fingerprints and observations stay private.
No executable image was extracted and no target instruction was executed.

This access shape is compatible with the existing explicit self-pointer and
static-TLS machinery. It does not justify another layout API or automatic
profile. The earlier positive-offset FS-relative diagnostic store occurs before
an error trap.
That observation does not identify errno, a canary, or a normally initialized
field. The canonical [static TLS address service](STATIC_TLS_SERVICE.md) remains
an explicitly registered provider using the current pool and plan. Its success
does not validate a guest DTV representation or a target import identity.

## What the public thread-pointer evidence adds

A public author's retained hardware experiment observes a nonzero user FS base
and zero GS base. That experiment skips setters and does not identify TCB
fields. A later experiment supplies a 4 KiB allocation with every word pointing
back to the allocation and reports surviving selected failing syscalls. This
construction obscures which pointer slots were used and cannot establish the
minimum extent, field meanings, or general syscall safety. These are reported
experiments, not runs reproduced by Neonwake. [Base-register probe and result][tp-probe]
[Supplied-allocation experiment][tp-allocation] [Retained result][tp-result]

One nearby probe labels operations 130/131 as FS/GS getters, contradicting the
128/130 getters and 129/131 setters used by the retained base-register probe.
It is excluded as field evidence. [Excluded probe][tp-excluded]

Other implementations are useful comparisons with narrower authority. AnyPS5's
examined self-pointer assertion is Linux-only. Its TLS-address tests exercise
host thread-local machinery. They do not measure a native console TCB.
ShadPS4 declares its own TCB fields and allocation geometry for another console
emulator. Those choices do not establish this target's layout.
[Host sysarch tests][host-sysarch] [Host TLS tests][host-tls]
[Other-platform TCB allocation][other-tcb]

## Main and companion arguments are different contracts

A public native application experiment records arguments reaching C main after
system launch and relaunch. Its measured relaunch does not prepend a program
name. System launch supplies an
empty first argument.
The pinned authored CRT consumes a leading count and inline argument vector,
conditionally registers its second incoming argument as cleanup, and supplies
null as main's third argument. This is consumer evidence for that CRT, not a
measurement of incoming cleanup identity, the complete argument-block tail, or
a normal-return cleanup sequence. The probe exits explicitly. Related projects
share foundation code and are not independent replications.
[Original native report][native-report] [Original probe][native-probe]
[Pinned authored CRT][native-crt]

The same project's explicit dynamic-load experiment supplies an empty size/pointer
pair. Its authored callback ignores those arguments and its constructor marker
makes a later manual invocation idempotent. That success cannot distinguish the
loader's automatic initializer selection or establish initial companion RDX.
A zero-valued result does not determine the policy for other return values.
[Dynamic caller][native-dynamic] [Authored callback][native-callback]

New bounded local fallback tracing establishes conditional behavior after a
wrapper receives its arguments. The inspected local fallback bodies do not
consume the incoming first two argument registers, while a nonnull callback
path would forward them. Earlier constructor/import paths remain separate:
whole-start argument independence is not established. Internal destructor
registration arguments are distinct from the original module-start callback.
A helper consuming a process-parameter getter's returned pointer does not make
that pointer an incoming module argument. A returned register value can be
observed without knowing how its missing external caller interprets it.

Therefore neither process argv/envp, an empty dynamic-load pair, a guessed
parameter pointer, nor null RDX can be selected as the authentic initial
companion contract. The existing explicit arguments and ownership policies
remain sufficient for authored tests. Required provider bindings and a verified
caller are still missing. A separately demonstrated CPU instruction gap belongs
to #63 and does not resolve these ABI questions.

## Observations required before admitting a target profile

- Correlate FS base, the loaded self word, a known TLS object's address and a
  provider-specific errno address on the same thread, both at entry and on a
  created worker. Record the native ABI and firmware context. A register base
  alone does not establish a self field or identify errno.
- Establish every consumed positive-offset word's meaning, initialization owner
  and lifetime. Establish allocator extent and alignment independently. Neither
  an accessed offset nor a generously sized successful allocation proves them.
  A proposed DTV needs actual resolution for distinct modules and evidence for
  generation and slot rules, including allocation and release ownership.
- Pair the initial companion call site with its entry observation: argument
  provenance, first selected initializer, callback identity/authority and return
  handling. Test distinguishable return values. Explicit later dynamic loads
  are a separate contract and trial.
- Observe main entry before its CRT, then distinguish normal main return,
  entry return and terminating service calls. If cleanup is nonnull, establish
  its registration and actual execution order relative to CRT finalization.
  Successful containment or registration alone does not establish cleanup.

No new runtime profile or configuration API is proposed. The next justified
implementation must address a demonstrated operation or an observed caller
contract, retaining canonical memory, thread identity and existing refusal of
unsupported behavior. This record changes no algorithm, dependency or runtime
cost. It preserves the missing evidence as a first-launch gate.

## Implemented admission and remaining blockers (#140)

Field status for the initial thread and created threads:

| Fact | Status | Enforcement |
| --- | --- | --- |
| Self word at tp + 0 | Public psABI requirement | The only admitted TCB access: an 8-byte read |
| Static TLS offsets, template, zero tail | Variant II rule and gABI PT_TLS | Existing plan, pool and relocation tests |
| Module identity | Minted per plan and checked by generation | `StaleModule`/`StaleThread` refusals |
| DTV pointer, DTV, thread-library word | Donor layout only | `tls-unproven-tcb-word` first stop |
| errno | Not a TCB word. The guest provider's location is unproven | TCB route refused. Neonwake's word lies outside the block |
| Dynamic TLS | Unsupported | Existing refusals |

See [TCB admission](TLS_LIFECYCLE.md#initial-thread-tcb-admission-140).

### Caller profiles admitted from private call-site decoding

Private static decoding of the target's main CRT entry and of one companion
initializer now establishes a bounded caller contract. The detailed
observations stay in ignored local reports. Only the contract below is
recorded here, under abstract names. No target bytes are used by the
fixtures and no title was executed.

- Decision: admit one companion initializer profile, `CallerProfile::C_LIBRARY`
  (RDI, RSI and RDX zero, DT_INIT status 0 checked), because the bundled C
  library's initializer passes its first two arguments only to a nonnull
  third-argument callback and otherwise returns 0, so zero arguments select
  the callback-free path and a nonzero status means the contract did not hold
  (enforced by `crt_profile_runs_the_companion_once_and_getters_share_the_writable_block`
  and `crt_profile_refuses_an_unproven_caller_a_wrong_status_and_a_loader_owned_main_init`).
- Decision: profiles are per module position, and a module with a planned
  call and no profile refuses the whole start before any call runs
  (`init::Error::Unadmitted`), because only that one initializer's convention
  is proven; another companion must not inherit it (enforced by
  `crt_profile_refuses_an_unproven_caller_a_wrong_status_and_a_loader_owned_main_init`).
- Decision: the status is the C `int` in EAX, read for DT_INIT only, because
  the psABI leaves RAX's upper half undefined for an `int` and array entries
  return nothing (enforced by the `UpperHalf` case and the array entry that
  returns 1 in `crt_profile_runs_the_companion_once_and_getters_share_the_writable_block`).
  A mismatch is `Error::InitStatus` (`init-status`) and the entry
  never starts.
- Decision: the CRT entry is built only by `InitializedEntry::crt` (the
  request constructor is crate-private), and it puts a callable cleanup in
  RSI, never null, because the CRT registers that register with the guest C
  library's `atexit` without a null test. `crt` checks the address against
  the Machine that runs the session: nonzero, in retained code and not an
  import slot, else `MissingFunction` before anything runs (enforced by
  `cleanup_is_callable_code_never_null_data_or_an_import_slot`). A host with no
  cleanup of its own places `machine::CLEANUP_STUB`, one authored `ret`, in an
  executable range it owns and retains for the Machine. The stub changes no
  guest state. Loader-owned finalization stays with `init::Lifecycle`; the
  stub does not run it.
- Decision: `InitializedEntry::crt` requires `MainOwner::EntryOwnsInitFini`,
  because the CRT calls main's DT_INIT itself, so a loader call would
  initialize main twice (`init::Error::MainOwnership` otherwise; enforced by
  `crt_profile_refuses_an_unproven_caller_a_wrong_status_and_a_loader_owned_main_init`,
  and the run test checks main's DT_INIT ran exactly once).
- Decision: the CRT entry block is argc then the inline argv vector at +8,
  with an empty envp and auxv, on the writable thread stack, because the CRT
  reads a 32-bit argc at +0 and argv at +8, passes main a null envp (main
  replaces it), and main stores its own `argv[0]` even when argc is 0. For
  argc 0 that store overwrites argv's terminator, and the empty envp's
  terminator at +16 still ends the vector; for argc 1 or more the terminator
  is untouched (enforced by
  `crt_profile_runs_the_companion_once_and_getters_share_the_writable_block`
  with argc 0 and 1).
- Decision: add the `ProcessArgc`/`ProcessArgv` services (family led by
  `ProcessArgc`), answering from the root entry's block itself, because the
  executable also imports kernel argument getters and they must return the
  same count and the same writable vector as the entry. The block address is
  bound once by the Machine session from the root's prepared frame. argc is
  read from the block on every call (one checked 4-byte read) and argv is the
  block's vector address. Nothing is copied, so a guest store to either is
  what the getters report (enforced by the `rewrite` case of the run test).
  Without an entry block a getter stops the session with
  `UnsupportedProfile` instead of inventing arguments (enforced by
  `argument_getters_without_an_entry_block_stop_the_session`). Both are O(1).

The earlier test `constructors_receive_only_supplied_registers_never_the_entry_block`
still holds: a profile's registers are exactly the supplied values and are
never derived from the entry block.

### Still blocked

Each item below remains a launch blocker until paired call-site and entry
observations exist:

- Every companion whose initializer convention is not decoded, including its
  DT_INIT shape and any relocation-filled constructor lists. Such a module has
  no profile and refuses the start.
- What the guest C library's environment initializer reads from the entry
  block beyond argc and argv. The profile supplies only the minimal tail
  (empty envp, auxv terminator).
- The meaning and execution order of the cleanup procedure at process exit,
  relative to CRT finalization. The stub only makes the registration callable.
- Return consumption beyond the admitted initializer's status, the startup
  order across several companions, and the main-versus-module parameter split.
- Thread-pointer accesses through register-relative FS forms were not searched
  exhaustively. The TCB refusal above stays in force for them.

## Source scope and licensing

All public references below are pinned. The hardware-research repository is
CC-BY-NC-4.0. It is cited only for reported observations, with no source
adaptation. AnyPS5 is GPL-2.0. The inspected ShadPS4 file is GPL-2.0-or-later.
The inspected native application's own probe files carry LGPL-2.1-or-later.
Its referenced foundation CRT is GPL-3.0-or-later. No code or implementation is
copied or adapted from these sources. No new hardware run was performed.

[tp-probe]: https://github.com/SocialMDev/ps5-14.10-research/blob/37def24f7e3b8c947403594faa45d5eee75679d5/results/43c_sysarch_gsbase_20261016_180744.txt
[tp-allocation]: https://github.com/SocialMDev/ps5-14.10-research/blob/37def24f7e3b8c947403594faa45d5eee75679d5/probes/phase17_new_vectors/384b_child_write_minimal.lua#L356-L413
[tp-result]: https://github.com/SocialMDev/ps5-14.10-research/blob/37def24f7e3b8c947403594faa45d5eee75679d5/results/phase17_new_vectors/384b_child_write_minimal_20261023_144828.txt
[tp-excluded]: https://github.com/SocialMDev/ps5-14.10-research/blob/37def24f7e3b8c947403594faa45d5eee75679d5/probes/phase17_new_vectors/87d_tcb_kptr.lua#L26-L87
[host-sysarch]: https://github.com/boykopovar/AnyPS5/blob/6c3d937e7ded3bee1b785211121006c05e2d7d18/core/libs/tests/GuestSysarch.cpp
[host-tls]: https://github.com/boykopovar/AnyPS5/blob/6c3d937e7ded3bee1b785211121006c05e2d7d18/core/libs/tests/GuestTlsGetAddr.cpp
[other-tcb]: https://github.com/shadps4-emu/shadPS4/blob/e771049b94e75517dbb8504ed159b0dce81f33b6/src/core/libraries/kernel/threads/tcb.cpp
[native-report]: https://github.com/mpereiraesaa/prospero-win/blob/3ef1678416bb3cd9727b02ed2d028f73580665ef/docs/HARDWARE_VALIDATION.md#L149-L167
[native-probe]: https://github.com/mpereiraesaa/prospero-win/blob/3ef1678416bb3cd9727b02ed2d028f73580665ef/native/relaunch_probe_main.c#L89-L119
[native-crt]: https://github.com/mpereiraesaa/ps5-native-app-boilerplate/blob/37dd53602bdead63936f718004555ba10154be48/tooling/native/app_crt.cpp#L50-L81
[native-dynamic]: https://github.com/mpereiraesaa/prospero-win/blob/3ef1678416bb3cd9727b02ed2d028f73580665ef/wine/ps5/pw_wine_unix_probe.c#L46-L82
[native-callback]: https://github.com/mpereiraesaa/prospero-win/blob/18115ce13e07cc3d70ca1a8a5a10ea6c8ef63dbe/tools/gen_prx_descriptor.py#L52-L79
