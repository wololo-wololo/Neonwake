# GPU submission and display providers (#141)

`nw_vulkan::provider::Provider` holds the backend handlers the GPU
submission and display providers call. They run on the
[ordered executor](GPU_SCHEDULING.md#ordered-guest-submissions-142). The
handlers perform the work; the guest binding to them is not qualified yet.

## What is implemented

| Handler | Work done |
| --- | --- |
| `open_display`, `close_display` | Handles 1–4 (`MAX_DISPLAYS`). A closed handle stays invalid until a later open returns it. |
| `register_buffer(display, index, address, attributes)` | Checks the attributes: RGBA8 or BGRA8, 1–8192 pixels, pitch at least the width. Resolves the whole range to one mapping and takes a nonblocking read lease, released at once, so the range is readable now; no lease is held while registered. Records the mapping identity. Indices 0–15 (`MAX_BUFFERS`); an occupied index is `BufferInUse`. |
| `unregister_buffer`, `attributes` | Checked against the display and index |
| `submit(queue, commands, dwords)` | Decodes the commands from canonical memory and executes them in order (`Executor::execute`). Every earlier submission has published, so this is their fetch point. Returns the submission number and its report: dispatches, transfers and interrupting releases. |
| `completed(id)` | True for every submission number returned. A submission is complete before `submit` returns. |
| `flip(display, index, argument)` | Accepted only for a registered buffer whose range still resolves to the mapping it was registered with: unmap or remap makes it `StaleBuffer`. A buffer a CPU writer's lease holds is `InvalidRange(Busy)`, not stale. Records the argument, the submission count before the flip and the buffer's canonical backing version, which includes every earlier submission's writes. |
| `flip_status(display)` | Flip count and the last flip |

Errors are typed (`provider::Error`), with no guest return codes yet.
Malformed commands fail with the decoder's reason. Execution refusals carry
the refused command's index.

## Not qualified, and so not bound

No guest import is bound to these handlers, and `enum Service` has no
variants for them. #141 requires, for each import:

- the exact signature and the record layouts it reads or writes;
- buffer and command ownership;
- queue and display identity;
- the return and error convention.

None of these has been qualified from target evidence. Public declaration
leads name the families but don't establish any of them. Binding an import
needs that evidence, and then a marshalling layer from its guest records
and return codes to these handlers. Until then the imports stay unresolved,
and a call to one is a first-stop refusal.

Also not done:

- Presenting a flipped buffer in a host window (`present.rs` has the
  presentation check), vblank timing and flip-queue depth.
- Asynchronous completion and completion events.
- More than one queue.

## Costs

| Operation | Cost |
| --- | --- |
| Display and buffer lookups | O(1) |
| Opening a display | O(4) |
| Registration and flip | O(log M) for M mappings, plus one nonblocking read lease |
| Submission | The decoder's and executor's documented costs |

Displays and buffers are fixed arrays, so nothing grows per frame.

## Tests

`crates/nw-vulkan/tests/provider.rs` runs on the GPU with validation on.

- `submissions_render_registered_buffers_that_flip_in_order`: ingests two
  authored submissions. Each shades a registered 16x8 buffer and releases a
  flag. The test checks the pixels, the completion numbers and that each
  flip comes after the submission that rendered it, with a newer backing
  version.
- `invalid_and_stale_resources_are_refused`: invalid display handles and
  indices, bad attributes, an unmapped or too-large range, double
  registration, malformed commands, a buffer that was unmapped and then
  remapped (both stale), re-registration, a closed display, and display
  capacity.
