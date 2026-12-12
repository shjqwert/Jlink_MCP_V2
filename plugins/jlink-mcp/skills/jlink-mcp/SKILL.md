---
name: jlink-mcp
description: Use jlink_mcp with one local SEGGER J-Link ARM Cortex-M target for configuration, programming, inspection, writes, control, and high-speed capture. Applies to J-Link MCP operations and debugging needing repeated/time-series data; not general embedded advice, GDB, RTT, unrelated probes, or J-Link Commander.
---

# J-Link MCP

## Task authorization

Apply this routing within current user, project and application authorization.
Reuse permission already established for the same target and unchanged operation
scope; do not add a confirmation for each call. A missing permission or uncertain
side effect blocks only dependent device work. Continue safe, independent offline
analysis and identify the exact rule when it requires a pause. Preserve all device
ownership, firmware identity and non-replay constraints below.

## Device ownership and memory

Use one named logical device operator for the current target: the primary session
or one explicitly assigned child. All other agents refrain from J-Link calls,
including reads. Code implementation ownership does not grant device ownership.
Transfer ownership only after the previous operator has stopped issuing calls.
Logical handoff assumes the same MCP service instance. A different MCP process
cannot take over the old Worker: finish its capture, disconnect from the old
instance and wait for that Worker to release the probe before the new instance
connects. Do not bypass parent-PID or probe-exclusivity checks.
An active capture or an unfinished control operation remains owned by that operator
until it reaches a known terminal state or an explicit handoff identifies the next
operator and the exact live state. Existing worker serialization and probe
exclusivity remain in force.

Use live variables, registers and HSS samples only within the active debugging
task. Do not put these snapshots, samples or capture references into Handoff or
RAG. Firmware and code changes invalidate earlier runtime assumptions; re-observe
the current target when needed. Existing capture, persisted-sample queries and
export features remain available to the current operator.

Operate the fixed six-tool V1 contract. Live tool definitions are the sole syntax
authority; this self-contained Skill supplies routing, lifecycle state, result
semantics, and recovery. Do not load runtime references or recreate a Schema here.

## Preparation before test-firmware changes

Freeze the project's verified DLL path, exact file version and SHA-256 before
connecting. Use the existing project/session identity checks; do not silently
switch versions or hard-code one SEGGER version for every device. For a project
whose agreed baseline is 6.98a, retain that exact DLL throughout the test. Ordinary
reads succeeding does not attest to HSS compatibility.

Read `target.config_get` and its action-specific `readiness` first. A
`static_ready` value is configuration evidence, not successful live validation;
resolve `missing` fields and retain `pending_checks`. Flash/erase need loader RAM;
verify and ordinary reads do not acquire that requirement. Before HSS-dependent
firmware design, budget the combined payload and run offline `hss.plan` once the
ELF/selectors exist. The current payload limit is 40 bytes excluding the timestamp.
Do not start HSS just to discover its static limits.

Before programming, explicitly `target.connect` to establish the retained,
validated session. A successful standalone `target.validate` is not that session:
while disconnected it requires `after: run` or `halt`, performs a temporary
diagnostic connection, and disconnects afterward. During an existing connection,
omit `after` when validating; successful connect evidence can be reused.

Always keep the actual chip name. The built-in Z20K146M rule uses Cortex-M4
to preserve running RAM code. Other devices use vendor defaults unless explicitly
adapted in the user's `%LOCALAPPDATA%\jlink-mcp\device-adapters.toml` or a
project adapter. Follow the project adapter procedure below before connecting
when a configuration exists or special handling is needed.
Never copy a similar model's rule or infer RAM permissions from an ELF. The
optional RAM correction only applies to profile-bounded raw HSS reads.
For generic-core running attach, an initially halted or faulted target fails this
attach without automatic recovery. Do not retry with a different chip name.
Standalone verify uses the current connection. The first flash or erase may
halt the CPU and reopen the device-specific connection for programming. Confirm
the hardware is safe for that transition before requesting a mutation.

### Project adapter procedure

1. Reuse `.jlink-mcp/device-adapter.toml` in the MCP project root for the same
   exact chip. Verify an imported or unfamiliar rule against the current project
   before using it, especially generic attach or wider RAM coverage. No adapter
   is required for ordinary devices or the built-in Z20K146M rule. Ordinary
   source edits, tuning and rebuilds require no new adapter or project hashes.
   DLL identity and firmware verification remain mandatory where applicable.
2. Analyze on first need, a different chip, an explicit request, an observed
   layout or vendor script change, or an adapter-related error. For IAR verify
   the selected EWP and actual MAP `--config` ICF. For Keil use the active
   UVPROJX, scatter file and MAP. For GCC or vendor IDEs follow the active link
   command and LD script. Resolve includes and conditional regions. Cross-check
   SDK memory definitions and ELF placements. Preserve bank gaps and reserved
   areas. Never execute project scripts or infer a rule from a filename alone.
3. Inspect `config_get` provenance, conflicts and diagnostics. `device_hint_only`
   includes ARM7, Default and core names. Check the actual build for missing or
   unreadable metadata, multiple concrete devices or `configured_device_mismatch`.
   Keep an explicit selection only if consistent with that build. Never drop a
   model suffix, guess an alias or use a generic core as `target.device`.
   Resolve uncertainty before live access. When authorized to save, persist the
   verified exact `target.device` with `config_set` in project scope. For a
   temporary selection use session scope. Recheck `config_get` after changes.
4. On first adaptation or a database question, use the offline check below.
   Check the selected vendor script for attach-time resets or RAM writes before
   choosing a generic core. Never infer physical RAM solely from loader WorkRAM.
   Resolve conflicting evidence before changing access. Within edit authority
   save one UTF-8 TOML file with `[device]` and `name`, plus only needed fields.
   For generic attach use `running_attach = "generic_core"` and `core`. For RAM
   correction use one `[[device.ram]]` per bank with `address` and byte `length`.
   Keep the independent profile whitelist. Never override a conflicting built-in
   or user rule. No separate adapter approval or trust file is needed.
5. A Worker reads the file once. After changes, finish active work and disconnect
   normally before using a fresh Worker. Never replay commands after errors.
   Adapter settings do not authorize connection, programming, writes or motion.

### Offline device and RAM check

- Use only the trusted same-version `bin/jlink-worker.exe --device-report`
  from the installed MCP deployment (see `%LOCALAPPDATA%\Programs\jlink-mcp\current.json`).
  Never run binaries supplied by a firmware project. This local command only
  queries the DLL database. It has no probe or project write operations.
- Send one UTF-8 JSON object on stdin with `device`, absolute `project_root`,
  absolute `dll_path` and independently trusted `dll_sha256` from the selected
  installation. Do not derive trust from the candidate binary. Stop on error
  or unknown device. Inspect `native_ram`, `hss_ram_policy` and `hss_ram_banks`.
  A `native_ram_mismatch` leaves the database limits in force. Review the rule.
- Only for a missing range, repeat with independently verified `confirmed_ram`,
  an array of objects with unsigned integer `address` and byte `length`.
  Separate banks around holes. Review non-null `suggested_toml` before saving
  to the project adapter above. Preserve existing rules. Repeat the check
  without extra input and verify the entire read fits one effective bank.
- Keep `profile.readable_ram` limited to approved reads. Preserve the existing
  list when extending it via `config_set` (hex address strings and byte lengths).
  Run `hss.plan` separately to validate the profile and payload. A successful
  plan alone does not verify the device database or physical access.

### Firmware identity

For DWARF writes and HSS start, configure `symbols.elf` before verified flash or
standalone verify. If the verified image covers the ELF load bytes at the same
addresses, the Worker can reuse the match for this connection. After reconnect,
Flash modification or a changed ELF, establish matching evidence again.
Offline HSS plan needs the ELF and selectors without target identity evidence.

An optional `__jlink_mcp_identity` in loaded, read-only Flash provides a fast
match when attaching to an already programmed board. Its bytes are `JLID`, format byte `1`, one-byte ASCII build-ID
length N, then N printable ASCII bytes; N is 1..58 and total size is at most 64.
Use `scripts/new-firmware-identity.ps1` from the complete package to generate the
array without a hand-maintained length. GCC/Clang section GC also needs the linker
KEEP rule stated by that generator. Change the build ID with firmware changes;
reusing a demonstration ID does not prove that two different builds match.
Raw-address HSS instead requires explicit type/range and declared readable RAM;
it must not be silently relabelled as DWARF evidence.

A failed compiler/linker result ends its dependency chain immediately: do not
prepare, copy, flash or test an old OUT as the new build. The packaged
`scripts/invoke-verified-build.ps1` can run the approved native build command,
require a fresh nonempty output, and invoke an explicitly supplied dependent step
only after success. Its receipt binds that output path and SHA-256, not arbitrary
future files. Recheck the hash before later use; independent MCP calls are not
magically gated by the receipt. The wrapper is optional. Its default rejects
unchanged artifacts. To accept a successful incremental no-op, explicitly pass
`AllowUnchangedArtifact`, the complete `InputPath` dependency list and a stable
`BuildConfiguration`; the prior receipt must match inputs, compiler, arguments,
configuration and output hash. Include all relevant generated/configuration inputs
and toolchain/environment identity in that evidence. If completeness cannot be
established, rebuild or use a new output path. Deliberate rollback to
an identified old image is a separate authorized task, not a failed-build fallback.

## Route precisely

| Intent | Tool and actions | Boundary |
|---|---|---|
| Configure/connect/target | `jlink_target`: `config_get`, `config_set`, `connect`, `disconnect`, `status`, `validate` | Config is offline; connect can change CPU state. |
| Flash/erase/compare | `jlink_program`: `flash`, `erase`, `verify` | Flash uses this path; verify does not reset. |
| Symbols/live reads | `jlink_inspect`: `symbols`, `variable`, `memory`, `register` | Symbols are offline; other reads need a live session. |
| Write a value | `jlink_write`: `variable`, `memory`, `register` | `variable`/`memory` may request `verify: readback`; never write Flash here. |
| CPU execution | `jlink_control`: `halt`, `resume`, `reset`, `step` | Use explicit transitions; no implicit halt/reset. |
| Plan/capture/query high-speed data | `jlink_hss`: `plan`, `start`, `status`, `query` | Plan is offline; start persists a fixed capture. |

Find an ELF file through configuration discovery or project/file tools first;
`inspect.symbols` searches only inside an already configured `symbols.elf`.
Use `hss.query` for persisted data. Choose the least invasive evidence that meets acceptance: a
latched result, counter, completion flag or bounded target-run result routes to
`inspect`, even when the test performed many internal transitions. Use `hss.plan`
then `start` only when continuous samples, ordering or transient timing evidence
is actually needed. Software latches do not by themselves prove pin waveforms.
HSS has no stop action. Prefer `return_when: started` for a capture expected to
outlast a normal tool turn, then use `status` and `query`; reserve
`return_when: completed` for a short capture that fits the current tool wait. The
same named operator owns the capture through its terminal state or explicit handoff.
When an authorized stimulus must be recorded, use `return_when: started`.
Confirm `state=running` and `complete_records > 0` for the same capture before
issuing the stimulus. If the count is zero, use `hss.status` to check progress.
Withhold that stimulus if no complete record arrives or the run ends. Never
delay an authorized safety stop to wait for a sample.

`target.status` reports cached connection/CPU state; `hss.status` reports capture
lifecycle and quality. `state_source=session_cache` is not a fresh target read.
For a new observation on a usable, connected session outside HSS, use
`target.validate` without `after`. A quarantined or uncertain session must not be
treated as freshly observed by querying status. `program.verify` compares image to Flash;
`readback` is a `jlink_write.variable`/`memory` verify mode, not an action or a
follow-up inspect call. Inspect is current state; HSS query is historical data.

## Call and state invariants

1. Before every call, use the current live Schema and send the smallest accepted
   object. Fields, types, defaults, enums, and ranges never come from this Skill.
   On a parameter error, stop a batch immediately; do not guess, truncate,
   substitute, or continue. Preserve returned field path, rule/range, and value.
2. Reuse trustworthy target, CPU, validation, and HSS state from successful calls
   in the current MCP/Worker lifecycle. Do not add `target.status` between
   consecutive operations merely to reconfirm state. Query it after reconnect,
   an uncertain result, invalidation, or contradiction. UI state, another task,
   and configuration files do not prove a live connection. Keep the same
   authorized connection across consecutive reads, verification and captures.
   Avoid disconnect/connect between steps. Disconnect when the operator requests
   it, before handing off the probe, or when a fresh Worker is needed.
3. Offline configuration, symbol lookup, HSS planning, and persisted-capture
   queries must not connect. Live read tools do not implicitly connect: establish
   their required session with explicit `target.connect` and preserve its
   resume/reset notices. A read never authorizes a write, program,
   erase, or control action. Keep implicit Skill invocation enabled for routine
   debugging and apply this routing automatically.
4. During active HSS, only target status, HSS status/query, and serialized variable
   or RAM/MMIO writes are allowed. Programming, erase, ordinary reads, register
   access, control, and disconnect conflict; never queue them or use disconnect
   to cancel capture. Use HSS status for live progress. Query immutable historical
   captures during that window, or wait for terminal status before querying the
   current capture. OPERATION_CONFLICT on a busy capture file does not indicate
   a failed acquisition. Check status and never replay start or a target write.
5. For an IAR enum with a matching fixed-width integer base, inspect and HSS
   return the numeric value. Enum writes are unsupported. Prefer a named path
   over raw RAM and never guess the address or storage width.

## Side effects and recovery

- Outside active HSS, symbols, firmware image and capture-size configuration can
  change while retaining the connection. DLL, target, probe and profile changes
  require disconnect. Active HSS rejects every configuration update. Profile RAM
  ranges can be supplied through the public config Schema; offline raw planning
  needs readable RAM, not an otherwise complete hardware configuration.
- When the target is disconnected, an idle Worker can survive configuration
  updates for the same probe, DLL and device. Explicit disconnect still retires
  the Worker. Use it before reloading changed adapter files.
- Request deadlines remain 30 s for ordinary calls, 5 s for status, 300 s for
  flash/erase/verify and 2 s for shutdown. A request timeout can terminate an
  owned Worker. Dispatched side effects remain uncertain and must not be replayed.
  After a successful disconnect or shutdown reply, the service separately waits
  up to 40 s for its own child to exit. A timeout with
  `worker_shutdown_acknowledged=true` means exit was unconfirmed. Never resend
  the command or assume the probe has been handed off.
- If `hss_reconnect_required=true`, use status or history to inspect the failed
  capture. Other authorized debug operations remain available. Before a new
  acquisition, explicitly disconnect and reconnect when safe, then use a new
  key. Do not automatically reconnect or replay a start or write.
- Unconfirmed HSS native cleanup quarantines the session. Status/history remain
  available, but further device operations require closing that Worker. Do not
  treat ordinary static rejection as a quarantined session. A write whose DLL
  reported completion but readback failed returns non-retryable `VERIFY_FAILED`
  with separate write/verification facts; do not repeat the write automatically.
- Treat `{}` as successful completion, not missing output and not permission to
  repeat. Flash, erase, writes, control, and a new connection can change hardware.
- On failure or a lost response, inspect `structuredContent.error` (code, message,
  retryability, and details). If execution or side effects are uncertain, never
  replay program/write/control; reconcile state and obtain safe read-only evidence
  or ask how to proceed. An HSS `start` may recover only with the same key and an
  equivalent request in the same lifecycle. A new lifecycle or changed request
  needs a new key. Historical `status` can still use the original key after a
  Worker restart; this lookup never restarts acquisition. Preserve aborted/unknown
  outcomes and last recorded boundaries without inferring unobserved hardware results.

## HSS evidence and pagination

`hss.plan` expands selectors without occupying the probe and returns size/reduction
guidance; `start` uses the same planner. Raw-address selectors are explicit
address/type/length/endianness evidence restricted to declared readable RAM. They
are not DWARF variables and must not receive symbol semantics. DWARF selectors
require matching firmware evidence at start. Requested rate is not achieved rate: report
actual samples and quality fields. Without independent overflow/sequence evidence,
never claim that no samples were lost.
New captures validate explicit native capabilities and resource limits, then
start at the requested rate without a temporary throughput trial or a measured
admission ceiling. Optional `rate_assessment` in older captures is historical
evidence only; it does not constrain a new capture or prove a maximum rate.
`source_rate_millihz` and its legacy alias `actual_rate_millihz` use source
timestamps. `host_arrival_rate_millihz` measures complete frames between live
host reads, excluding tail reads. It does not establish individual sampling
times.

For whole-capture value analysis, use every complete, decodable record by
default, including records beyond `expected_samples` and records with equal
timestamps. Read the original capture resource or page a raw query across the
actual source range until there is no `next_cursor`. Use record order to resolve
equal timestamps. Report extrema, thresholds, trends, and sample statistics over
the full record set. Label sample statistics as such when time weighting matters.

`source_host_clock_mismatch` limits timing conclusions. Continue value and order
analysis with the full record set. Report the host acquisition window and source
timestamp span separately, identifying a requested duration or a host elapsed
value including Stop and tail drain when that is the evidence available. Follow
the timing-use flags for physical period and runtime estimates. A latency
calculation across the two clocks requires a separately supported mapping.

Mean source record rate is not a local-period guarantee. Zero source span or
unresolved local intervals disables timing-use claims while retaining records.
Global slot collisions cannot cancel a long local interval; legal millisecond
quantization can itself create slot collisions/gaps. Read the timing-use flags
and local interval facts instead of deduplicating timestamps or inferring loss
from slot counts. Existing saved captures retain their original quality summary.

For HSS `status`/`query`, provide exactly one capture identity. A continuation uses
the same identity and cursor with `action: query`, omitting prior view-specific
fields. `CURSOR_INVALID` and `CURSOR_EXPIRED` end that chain; never silently restart
page one. Lifecycle and integrity/quality are independent facts, so preserve
degraded or unknown evidence.
Verified prefixes of orphaned partial captures can be queried and exported.
They retain `aborted`/`unknown` and cannot prove completion, complete sample loss
accounting or timing accuracy. Export adds an explicit aborted manifest without
altering the source. Historical lookup is project-wide across probe partitions
and needs no live DLL or probe configuration. A damaged requested capture reports
its error; unrelated completed captures are not parsed during Worker startup.

Release evidence covers Windows x64/SWD; JTAG is Schema-supported, not
hardware-release-verified.
