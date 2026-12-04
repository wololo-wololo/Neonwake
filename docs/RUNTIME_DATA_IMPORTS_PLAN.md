# Runtime data imports: research and plan (#130)

Research and implementation plan, 4 December 2026, for launch gate L1. Baseline
main `cc79ac10`. The contract that the implementation follows is in
[runtime data imports](RUNTIME_DATA_IMPORTS.md). Nothing here is a title startup
or playability claim. No guest instruction ran during this research.

## What a data import is

An ELF dynamic symbol of type `STT_OBJECT` (1) names storage, not code
([gABI symbol table](https://gabi.xinuos.com/elf/05-symtab.html),
[dynamic linking](https://gabi.xinuos.com/elf/09-dynamic.html)). An undefined
object symbol is satisfied by the address of a definition owned by some other
module: the importer receives a pointer, never a copy, unless the link uses a
copy relocation. Every importer of one definition must see the same address, so
one owner provides one storage identity for the whole process.

On x86-64 the relocations that can take an object address are `R_X86_64_64`
(S + A), `R_X86_64_GLOB_DAT` (S) and `R_X86_64_COPY`. `R_X86_64_JUMP_SLOT`
names a procedure linkage entry, which is meaningless for storage. TLS objects
are type `STT_TLS` (6) and are handled separately by the static TLS plan
([checked linking](CHECKED_LINKING.md)); they are not data imports here.

## What the current linker does with them

- Preflight records every undefined symbol with its type, binding, exact newer
  namespace identity (module, library, NID, versions, symbol kind) and outcome.
- `BindingPlan::strict_diagnostic` binds an object to a unique supplied guest
  definition exactly as it binds a function. That path is already correct: the
  provider's storage is a canonical LOAD backing and the patch is S + A.
- The service catalog binds only `NOTYPE` and `FUNC` kinds (`Catalog::find`
  returns `Unsupported` for any other kind, and `bind_services` skips them).
  A service entry is a reserved dispatch identity, not storage, so it must
  never stand in for an object. An object import with no supplied definition
  therefore stays `MissingProvider` and the link refuses. That is the correct
  refusal, but there is no way to bind a qualified object at all.
- `summarize` and `startup-check` count such rows as unresolved.

## Measurement on the target title

A private read-only probe over the same inputs that `startup-check` admits
(fingerprinted before and after, unchanged) inventoried the undefined object
imports. Identities, modules, roles, counts and relocation sites stay in ignored
`local/`. The public conclusion is only this: the target title has strong
undefined object imports with no supplied provider; two of their roles have
established semantics (below), and at least one does not. Object imports that a
supplied guest defines already bind correctly and are not affected.

## Semantics of the two qualified objects

The console runtime is FreeBSD-derived, and the existing startup research
already uses pinned FreeBSD sources as semantic references (not as code to
copy). The two roles have stable, documented FreeBSD semantics:

1. **Stack-protector guard.** FreeBSD defines `long __stack_chk_guard[8]`
   (64 bytes, `long` alignment, writable `.data`), zero in the image and filled
   by a constructor that runs before any protected code, from the kernel's
   random source (the `AT_CANARY` auxiliary vector, or `KERN_ARND`), falling
   back to a fixed "terminator canary" only when both fail
   ([release 11.0 stack_protector.c](https://github.com/freebsd/freebsd-src/blob/release/11.0.0/lib/libc/secure/stack_protector.c#L46-L75),
   [pinned libc_stack_protector.c](https://github.com/freebsd/freebsd-src/blob/860f88a7be61798289bbb62fe80a243186c3c324/lib/libc/secure/libc_stack_protector.c#L48-L97)).
   Compiled x86-64 code reads the first word through the GOT and compares it in
   each protected epilogue. Any value works while it stays constant, but a
   constant or zero guard removes the protection the guest depends on, so the
   issue forbids it. Plan: 64 bytes, 8-byte alignment, writable, initialized
   from caller-supplied random bytes whose first word is nonzero, with the
   source recorded. The repository itself never invents the bytes.
2. **Process-name pointer.** FreeBSD defines `const char *__progname = ""`
   (an 8-byte pointer, writable so `setprogname` can change it) and the CRT
   start sets it to the part of `argv[0]` after the last `/` when `argc > 0`
   ([release 11.0 ignore_init.c](https://github.com/freebsd/freebsd-src/blob/release/11.0.0/lib/csu/common/ignore_init.c#L45-L102),
   [pinned setprogname.c](https://github.com/freebsd/freebsd-src/blob/860f88a7be61798289bbb62fe80a243186c3c324/lib/libc/gen/setprogname.c)).
   This repository deliberately derives no argument vector automatically
   ([main CRT ownership](MAIN_CRT_OWNERSHIP.md)). Plan: the pointer and a
   NUL-terminated copy of the basename of an explicit caller-supplied `argv[0]`
   both live in owned guest storage; the pointer is the string's guest address.
   Without that explicit input the object is refused, not defaulted.

The size of either object in the console library is not established by the
supplied inputs. The plan uses the FreeBSD definitions, records
that choice, and refuses any importer that declares a nonzero size different
from the provided one. Neither choice is a console ABI proof.

## Unqualified objects

Any object whose provider, size, contents and consumer are not established
stays refused: no zero-filled, guessed or name-derived object is created for
it. Names in public stub declarations, or historical emulator leads, are not
proof. Qualifying one needs evidence of who reads it and what it must contain.

## Design

Two layers keep semantics out of the loader:

- **Loader (generic).** The services `Resolver` gains optional object
  declarations: size, power-of-two alignment and an initializer that is either
  exact bytes or one guest pointer to an offset inside another declaration in
  the same region. A declaration is exported only when `find_object` returns a
  token for an exact newer-family identity of kind `OBJECT`; other declarations
  (the name string) are internal. The services `Layout` gets an explicit,
  page-aligned object region base. Linking binds missing strong `OBJECT`
  imports to exported declarations, lays the declarations out once, and
  allocates **one** canonical backing mapped read-write at that base. All
  importers of one identity receive the same guest address; the bytes go
  through the same `Memory` write path as LOAD bytes, so there is one backing
  identity and ordered canonical versions. No host pointer, service entry or
  function token is ever stored as an object.
- **Catalog (semantics).** `nw_exec::services::catalog` gains two object kinds,
  `StackGuard` and `ProcessName`, and explicit initial values (64 guard bytes,
  `argv[0]`). The private manifest gains an `object <Object> <scope...> <nid>`
  directive. Missing initial values, a zero first guard word, a second
  identity for one kind, an identity that is also a service key, or a guest
  that defines or exactly exports a claimed identity all refuse.

Relocation rules for an object target: `GLOB_DAT` = S; `R_X86_64_64` = S + A
only when 0 <= A < size (a pointer inside the object); `JUMP_SLOT` and every
other kind refuse. TLS kinds keep their own refusal. Weak object references
remain refused as before.

`startup-check` gains `--program-name <argv0>` and draws the guard bytes from
the host operating system's random generator, reporting `guard_entropy` and
`program_name` as explicit settings and `catalog_bound_object_requirements` as
a new count. The worker record version becomes `NWSTART4`.

## Costs

For S symbols, J object declarations (J <= 64) and R relocations: declaration
validation and layout are O(J); binding adds O(S log K) for K object keys;
patch planning stays O(R log R); the region writes are O(J + B) for B <= 64 KiB
declared bytes. One extra backing and mapping are charged against the existing
mapping, mapped-window and logical-capacity limits before allocation.

## Validation plan

Authored fixtures (no private bytes) will cover: three importers of one object
receiving one address; the guard bytes and progname string read back through
the canonical memory; GLOB_DAT and in-range ABS64 patches; out-of-range addend,
JUMP_SLOT, nonzero size mismatch, weak object, missing layout, overlap with
module/service/reserved ranges; guest definitions or exact candidates for a
claimed identity; stale tokens from another catalog; storage released on close;
and manifest accept/refuse cases. Then pinned Rust 1.98.1 formatting, Clippy
for Windows and Linux targets, debug and release workspace tests, replay and
status, compiled mutations of each new gate, a 100-process repetition sweep and
an independent review. The real private `startup-check` must show the
unresolved count drop by exactly the qualified rows while unqualified objects
stay unresolved; its numbers stay in ignored `local/`.
