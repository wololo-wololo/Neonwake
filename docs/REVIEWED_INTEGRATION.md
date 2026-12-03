# Reviewed PR integration

This branch combines the reviewed startup, canonical-memory, wave-lowering,
NGG, shader-cache and descriptor submission work in one change against main.
Merge commits retain every listed head and the authors' original history.
The component PRs remain the detailed review records; the umbrella review
covers combined behavior and resolution of their interactions.

The integration starts at main `80b7bbcf13d5ef127bc5fbb7e5518a806fec7db2`.
No issue is closed by inclusion. Unsupported execution and device profiles
remain explicit rejections. Authored subsystem checks do not establish
target-title startup, gameplay, fidelity or performance.

## Included revisions

| PR | Included head | Scope |
| --- | --- | --- |
| [#46](https://github.com/wololo-wololo/Neonwake/pull/46) | `a143862537c856041db3765b364b5576a0a7feca` | Fix canonical alias publication and execution resource lifetimes |
| [#87](https://github.com/wololo-wololo/Neonwake/pull/87) | `66234f6c135639122446471b00f8b7d9fe6acc55` | #64: native canonical pointers and general guest-stack execution |
| [#89](https://github.com/wololo-wololo/Neonwake/pull/89) | `be94f3f8ee76e0fb47daded02d020dd279ac9cad` | #8 WP1: guest wave modes, wave-lowering selection and cache key |
| [#90](https://github.com/wololo-wololo/Neonwake/pull/90) | `a5ead6c86897ff66693891a38d76a05bc948a23b` | #8 WP2: partial compute waves and lane identity from subgroups |
| [#91](https://github.com/wololo-wololo/Neonwake/pull/91) | `09c85d07f4ba03751dca3d60b97513f7add89bc3` | #88: record the guest NGG primitive-shader contract |
| [#92](https://github.com/wololo-wololo/Neonwake/pull/92) | `0b8e81038ecdc87ba9038133811485d0e9f44837` | #88: gate the mesh path on the device profile and build mesh pipelines |
| [#93](https://github.com/wololo-wololo/Neonwake/pull/93) | `0610e686ad4d86f629fe93d974aeb939ad0aa013` | #88: decode the NGG stage registers into the mesh cache key |
| [#94](https://github.com/wololo-wololo/Neonwake/pull/94) | `1e98112546958a4f2949f33a26415bc4c37ed12a` | #8 WP3: paired wave64 compute on 32-lane subgroups |
| [#95](https://github.com/wololo-wololo/Neonwake/pull/95) | `f8c5b778bbf21d37780804c2424574a333aba518` | #88: form NGG subgroups on the host and synthesise their launch inputs |
| [#96](https://github.com/wololo-wololo/Neonwake/pull/96) | `661b0e7af69173201b8b7af034affc52ee71e0f8` | #88: lower NGG primitive shaders to mesh shaders (Native, slice 1) |
| [#97](https://github.com/wololo-wololo/Neonwake/pull/97) | `a2650a7fa8884abf7b6cfaa204047a1b2fb62057` | #66: run canonical TLS threads through initializers and entry |
| [#98](https://github.com/wololo-wololo/Neonwake/pull/98) | `ea6e3f2c1103afe589fb177189e74ff492e76e51` | Drive startup services from canonical guest execution |
| [#99](https://github.com/wololo-wololo/Neonwake/pull/99) | `44142f79de3879707f741b38e96d906ce1cdb21e` | #8 WP4a: vertex waves (LaneWave) and passthrough NGG as host vertex shaders |
| [#100](https://github.com/wololo-wololo/Neonwake/pull/100) | `3721356f7d1826025ece3296736c7edfb8cd9496` | #8 WP4b: pixel quads as guest waves (QuadWave) |
| [#101](https://github.com/wololo-wololo/Neonwake/pull/101) | `d5f749b64ed63464abb63e05f61355305fd422b0` | feat(loader): checked diagnostic linking with TLS and service ownership |
| [#102](https://github.com/wololo-wololo/Neonwake/pull/102) | `c7cba32ad10868e4ace9d638fb983ea46d0d205f` | Add the checked POSIX clock_gettime provider |
| [#103](https://github.com/wololo-wololo/Neonwake/pull/103) | `7c3972c8d29e98cda930877921877885506fa67d` | #66: inspect raw startup parameter envelopes |
| [#104](https://github.com/wololo-wololo/Neonwake/pull/104) | `da5d9fbc51723390a95b283de9176485ad39b92c` | #66: delegate main init and fini to an explicit CRT owner |
| [#105](https://github.com/wololo-wololo/Neonwake/pull/105) | `409d3231941b3c3232b55730ea3f40858801984f` | Integrate the POSIX clock catalog with checked linking |
| [#106](https://github.com/wololo-wololo/Neonwake/pull/106) | `e5cea7bbd99f2fec459423900e6da35d4d62a66f` | nw-shader: pixel addtid lane slots and wave64 mask projection (#8 WP4c, WP6) |
| [#107](https://github.com/wololo-wololo/Neonwake/pull/107) | `c71e99ec880e047f24d89487fa3b12a5bc677179` | Integrate startup and wave-lowering stacks |
| [#108](https://github.com/wololo-wololo/Neonwake/pull/108) | `4f67eeedd50d4c478c804d9c35ef38a0bd9674a9` | #66: delegate selected companion preinit arrays to their CRT |
| [#109](https://github.com/wololo-wololo/Neonwake/pull/109) | `fb17b599b8e2c591e5e70c26c4d94ccdd3347051` | Resolve static TLS addresses through canonical guest threads |
| [#110](https://github.com/wololo-wololo/Neonwake/pull/110) | `390d440ca01895d2a39a66310d189fd9df7705c7` | Integrate companion CRT and static TLS startup with the wave stack |
| [#113](https://github.com/wololo-wololo/Neonwake/pull/113) | `3278163b7ff70555e070d534431bbfdda94ed6c2` | #66: accept empty shared preinit metadata without scheduling work |
| [#114](https://github.com/wololo-wololo/Neonwake/pull/114) | `dd8fc811b59218ad67c05092982f8a36ade812fe` | #15: Measure compile stages and pipeline creation; version module keys |
| [#115](https://github.com/wololo-wololo/Neonwake/pull/115) | `119482752f89bf62a3286407e670dcc7c8d83ca5` | #63: execute verified VEX.128 companion startup operations |
| [#116](https://github.com/wololo-wololo/Neonwake/pull/116) | `a07be0602c8e532244b91751f4eda84e3bd4ff8d` | #15: single-flight shader compile jobs |
| [#117](https://github.com/wololo-wololo/Neonwake/pull/117) | `a8e602991d0cea3d9b0ae7f0a6b438c291c37deb` | docs: establish remaining TCB and startup argument evidence gates |
| [#118](https://github.com/wololo-wololo/Neonwake/pull/118) | `f32c0309b183ca8b1cb79028a77bb2fa9ea4d293` | #15: persistent host VkPipelineCache with checked blobs and atomic saves |
| [#119](https://github.com/wololo-wololo/Neonwake/pull/119) | `bc7b51532db0b146f9c57ac9630c3ceaa168b70d` | #111: bind translated modules through a descriptor-buffer ring (no per-dispatch descriptor sets) |
| [#120](https://github.com/wololo-wololo/Neonwake/pull/120) | `a13dc1fd1436377e5c34972aadad63a484b08fba` | #111: measure VK_EXT_external_memory_host import and decide against it |
| [#121](https://github.com/wololo-wololo/Neonwake/pull/121) | `8b4ea0c0275534f4964090e330ee95f6fcbf1845` | #66: admit bounded canonical memory headroom for later owners |
| [#122](https://github.com/wololo-wololo/Neonwake/pull/122) | `78dc0d36f476a3ad14c517f9eb9c6d9874986c63` | #111: shadow registers, incremental pipeline keys and allocation-free decoding |
| [#123](https://github.com/wololo-wololo/Neonwake/pull/123) | `e05bff3b64e6e600ea7fbd22935c0e4631a26826` | Contain the Windows diagnostic worker before execution |
| [#124](https://github.com/wololo-wololo/Neonwake/pull/124) | `3fb3ddb1e3a78a7ddb5b50c6a6a9361ed6aa3c07` | feat(exec): retain bounded first-stop failure evidence (#63) |
| [#125](https://github.com/wololo-wololo/Neonwake/pull/125) | `d307d51573ac48a364edbffa8e36806300843eff` | #67: Run bounded process exit callbacks through Machine |
| [#126](https://github.com/wololo-wololo/Neonwake/pull/126) | `257edc4d5b7be8bfe3bf4a069e068529fd6a820f` | feat(cli): bound real-file startup admission (#66) |
| [#127](https://github.com/wololo-wololo/Neonwake/pull/127) | `b7c54c7dbc9d0c9a824bc29963f440e955aba347` | Integrate bounded startup admission and failure evidence |
| [#147](https://github.com/wololo-wololo/Neonwake/pull/147) | `990b47918cc12c4c9cdaf2513e3f22d9193fa347` | #63/#67: stop the wake and driver tests failing under load |

## Integration findings

The merge resolutions preserve the following contracts:

- Native mesh emission and Paired compute, LaneWave vertex and QuadWave pixel
  emission remain separate, explicitly selected paths. Mesh status flags have
  distinct bits from helper-write failures. Public geometry options reject
  excessive user-data indices before translation, and resource planning retains
  checked dense indexing for both mesh and passthrough launch registers.
- Compiler jobs and measured compilation share the selected emitter and retained
  variant lookup. Compiler version 2 invalidates keys for the combined emitted
  interfaces. Capture, translation, planning and emission remain measured
  separately; asynchronous compilation retains its bounded single-flight queue.
- The canonical TLS reads from the startup stack coexist with retained execution
  resources, retryable TLS retirement and stale mapping-identity rejection.
  The shared call-frame and initializer-span helpers preserve reported execution
  phases, budgets and the no-op behavior of empty preinit arrays.
- Device profiles retain the complete mesh limits and wave/quad feature checks.
  Persistent pipeline caches respect explicit GPU finalization and quarantine;
  cache loading still requires trusted driver-produced bytes.
- The copy-allocation test measures only the calling thread. This removes a
  libtest cross-thread race while retaining the original zero/four-allocation
  limits per copy. A second-thread allocation and counter wrapping are covered.

The added admission checks and status-bit assignment have constant cost, except
geometry user-data validation, which is linear in the already bounded option
entries. The allocation counter adds constant test-only TLS work. Combined
compilation uses the existing bounded compilation, planning and retention costs;
it does not introduce another compile or a scan over unrelated shader entries.
The component documents retain their algorithm bounds and measurements.

## Validation

Validation is in progress. Final results and limits will be recorded here
before the umbrella is ready for acceptance. Individual PR test results
are not a substitute for checking the combined revision.
