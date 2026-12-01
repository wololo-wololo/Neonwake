# Playing the target title: acceptance contract

Revised 1 December 2026. Neonwake's primary goal is to make the target title playable
on Windows x86-64 PCs through a Rust-based PS5 translation layer. General-purpose
compatibility is outside scope. Rust, Vulkan, synthetic fixtures and replay are
means of reaching that goal; subsystem completion alone does not establish it.

These are initial acceptance targets, not measured capability, hardware requirements
or a delivery promise. NW-15 / [issue #16](https://github.com/wololo-wololo/Neonwake/issues/16)
owns the integrated gate. Keep its published criteria synchronized with this file.

## Claim scope and evidence

Use separate statuses: bootstrap, synthetic guest execution, synthetic graphics,
target boot, interactive gameplay, and playable on the tested profile. Each needs
its own evidence; passing an earlier stage cannot imply a later stage.

Before testing, freeze a private scenario manifest covering startup, normal gameplay,
progression, save/load, a demanding streaming route and scene transitions. Record
the exact title build and scenario identities privately. Public reports use neutral
scenario IDs only. Report the Neonwake commit, OS, CPU/GPU/driver, RAM/VRAM, resolution,
settings, required feature profile, cache state, run durations and measurement methods.
Do not silently reduce settings, omit a failing scenario or change thresholds to pass.

All gates below must pass on the same supported profile. Missing input, measurement
or reference evidence is untested/unverified and blocks the playable claim. Passing
this suite supports only the tested build, profile and scenarios; it does not prove
full-game completion or compatibility on untested hardware. Keep untested progression
and known limitations visible. Test another GPU vendor before broadening that claim.

## Required gameplay gates

- **Startup and control:** cold-launch the actual title through its menus into
  controllable gameplay on three fresh process starts. Exercise menu navigation,
  movement, camera and the actions required by the selected gameplay scenarios.
  Verify the supported input device, pause/resume and focus loss/recovery without
  stuck controls. Record controller disconnect/reconnect behavior where supported.
- **Progression:** complete at least two distinct representative gameplay objectives
  or progression checkpoints through normal player input. Verify the resulting state,
  transitions and continued play; no debug jumps, success stubs or bypassed scripts.
- **Save and resume:** exercise every save/load mechanism needed by those scenarios,
  including autosave/checkpoints when used. Complete three save -> exit process ->
  relaunch -> load cycles, verifying persisted progress and player/world state each
  time. Use disposable test profiles. No save corruption, lost progress or simulated
  persistence is acceptable.
- **Streaming, audio and presentation:** traverse the fixed demanding route and
  scene transitions repeatedly while interacting. Required assets and geometry must
  arrive correctly; audio must remain present, synchronized and free of persistent
  dropouts. Verify presentation and window/focus recovery on the supported profile.
- **Fidelity and semantics:** compare representative images and temporal sequences
  with trusted reference evidence, using recorded tolerances. Preserve all required
  shaders, ray tracing, denoising, postprocessing, writes and gameplay services.
  Require zero strict correctness events, skipped required work, placeholder memory
  or fake-success imports. Document artifacts; any artifact affecting gameplay or
  violating the recorded fidelity tolerance blocks the gate.

## Performance and endurance gates

- **Frame delivery:** initial floor is 30 presented FPS averaged over each predefined
  active-gameplay segment, with frame-time p95 <= 40 ms and p99 <= 66.7 ms in each
  segment. No active-gameplay frame interval may exceed 250 ms. Include traversal,
  interactions and first-use compilation; report p50/p95/p99, worst interval and
  stall counts. Synthetic frames or duplicated presentation cannot inflate results.
- **Cold and warm runs:** run the same scenarios with empty Neonwake shader/pipeline
  caches and with populated caches, reporting driver cache state separately. Both
  must pass. Predesignated menus/loading screens are measured separately with their
  durations and completion recorded; gameplay streaming and shader stalls cannot
  be relabeled as loading to exclude them from the gate.
- **Responsiveness:** measure input-to-visible-response latency with a documented
  reproducible method and at least 100 samples for each selected gameplay action.
  Require p95 <= 150 ms. Host event timestamps alone do not measure display response.
  Missing latency evidence leaves this gate unverified.
- **Endurance:** complete three independent 30-minute interactive runs, including
  at least one cold-cache run, plus one continuous two-hour interactive session.
  Repeat gameplay, streaming, transitions and save/resume checks; idle menus and
  looping captured frames do not count. All gameplay segments must meet the same
  correctness and performance gates with no crash, hang, device loss or save damage.
- **Memory:** record host committed/resident and device-memory peaks and time series.
  Declare per-profile memory budgets before testing. Stay within them with no
  allocation failures or progressive growth across repeated equivalent routes after
  warm-up; investigate growth instead of hiding it with process restarts.

## Work selection and reporting

Prioritize the next demonstrated blocker to playing the target title. Foundations
remain necessary, but each issue must identify the gameplay gate it enables or the
evidence it collects. Add only required guest services and demonstrated semantics.
General-purpose compatibility, speculative coverage and unrelated polish are out of
scope. Promote measured memory, compilation or RT performance work when it blocks
the playability gates; correctness remains a prerequisite for accepting its output.

NW-15 tracks missing input/audio/I/O, persistence and progression work as linked,
scoped blockers with owners before integration acceptance. Conditional features may
be marked not required only with evidence for the frozen target scenarios. No
required gameplay gate can be waived by closing a dependency as not required.

Publish a sanitized pass/fail/untested matrix for every gate and scenario, links to
blockers, the measured profile and remaining coverage limits. Keep identifying names,
paths, captures, game files, firmware and keys out of code, commits, issues and public
reports. Use only "the target title". Changes to this contract require an explicit
rationale and review before a new acceptance run, with previous failures retained.
