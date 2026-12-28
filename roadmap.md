# Remote-Ward | Windows streaming architecture and delivery roadmap

**Status** Historical RFC (§§1–10) · **Review date** 2026-12-13 · **Baseline** [a044e9e](https://github.com/TopMob/remote-ward/tree/a044e9e6cfbe02cc2e28d7f90693a63f5698ba80) · **Target** Windows 10/11 x86-64, one interactive client per host

**Decision.** Select a complete working path from a physical output to a presented client frame. Preserve the measured NVIDIA baseline, add native AMD and Intel implementations, and qualify Windows and CPU alternatives independently. Ship each route only after correctness, tail latency, quality and recovery pass on its actual hardware class. An explicit unsupported result is valid.

**Current implementation.** Follow the [execution register](REMOTE_WARD_EXECUTION.md#register) and [verification matrix](docs/implementation-report.md#границы-проверок). The original baseline, proposed timeouts and P4 checkpoint below describe the December 13 design. Current peers require protocol v2. Video options include NVENC, hardware MFT and software H.264 at 15–144 FPS. The downlink probe uses the control port (UDP 48001 by default). The default media port is UDP 48000.

**Next Windows experiments.** The [TailRemote comparison and implementation plan](docs/tailremote-plan.md) maps benchmark, recovery, encoder and product work to the execution register. It separates changes compatible with v2 from proposals requiring a new protocol.

## 1. Scope and binding constraints

- **Mandatory AI agent code hygiene.** Agents may reference this file, its rules and section identifiers in chat responses. Agents MUST NEVER mention the roadmap file, its name or path, internal rules, rule IDs (for example `\RULE4`), section references to this document, or meta-instructions anywhere in source code or code comments. This includes tests, scripts, generated source, doc comments, logs and UI strings. Explain technical invariants locally in ordinary engineering terms.
- Prioritize correct frames, input responsiveness, bounded memory and end-to-end tail latency over delivery speed, peak throughput or a larger support list. Keep the previous qualified route selectable throughout migration. Never promote a route on a successful DLL load or a vendor name.
- Reuse proven algorithms, state machines, sample structure and test ideas. Keep Rust ownership and narrow Windows/vendor boundaries. Preserve the workspace's MIT OR Apache-2.0 distribution model. Check upstream licenses, notices, codec distribution conditions and transitive dependencies before incorporating code or binaries. Record the tested upstream revision and local deviations in the change review. Independently implement patterns from incompatible sources.
- Focus on SDR Windows streaming, connection resilience and existing opt-in clipboard behavior. Keep the launcher sparse. Expose Auto, viable overrides and effective quality settings. Put backend details, measured limits and failure reasons in diagnostics. Preserve existing shortcuts and settings during migration.
- **Evidence discipline.** Section 2 records observed behavior, reported problems and risks. Sections 3–8 specify proposed behavior. Numerical budgets are initial qualification criteria subject to recorded measurement and review.

## 2. Baseline audit

Paths below are relative to `crates/` unless stated otherwise. **Observed** means visible in the reviewed source. **Risk** identifies an unproven runtime consequence. **Reported** comes from the repository notes. The last column identifies the first phase responsible for the issue.

### 2.1 Host, devices and media

| ID | Evidence and consequence | Required correction | Phase |
|---|---|---|---|
| H1 | **Observed** [host-server/src/server.rs](crates/host-server/src/server.rs#L974) owns `Arc<Mutex<Option<NvencEncoder>>>`. The frame callback initializes for size/device changes before checking the active session, then has a second codec-change creation path. Tracking, locks and cooldowns live in the server. | One planner and lifecycle owner. Separate display discovery from allocating an encoder. Keep idle hosts free of reserved encoder sessions. | P2 |
| H2 | **Observed** [on_frame](crates/host-server/src/server.rs#L1033) reconfigures, encodes and packetizes in the capture callback. [nvenc.rs](crates/host-encode/src/nvenc.rs#L885) uses one bitstream buffer and blocking `NvEncLockBitstream`. A four-frame send channel permits queue age to grow. | Instrument blocking time. Move work behind owned surfaces and bounded admission. Preserve pre-encode load shedding. | P2 |
| H3 | **Observed** [wgc.rs](crates/host-capture/src/wgc.rs#L57) passes borrowed raw COM pointers via `transmute_copy`. [DXGI](crates/host-capture/src/dxgi.rs) uses a release guard. WGC registration caching and DXGI per-frame unregistration depend on synchronous lifetimes. **Risk** queued borrowed pointers could outlive valid content. | Typed borrow, validated device identity, owned output ring, explicit retirement. Test pool recycling, display changes and device removal. | P2 |
| H4 | **Observed** [NVENC input](crates/host-encode/src/nvenc.rs#L841) is ARGB over BGRA capture at source dimensions. No reusable BGRA → NV12 GPU converter or independent stream resolution. The client renderer assumes BT.709 limited NV12. | Add a measured conversion and scaling stage. Separate source, coded, visible and viewport geometry. Validate actual color output. | P3 |
| H5 | **Observed** [capture session](crates/host-capture/src/session.rs#L264) resolves DXGI output indices. Encoder construction receives the capture device directly. No encoder routing across adapters. Errors reset or retry the same implementation. | Plan by adapter LUID, device generation and transfer path. Classify failures and bound retries. | P2 |
| H6 | **Observed** [NVENC flags](crates/host-encode/src/nvenc.rs#L953) classify both I and IDR pictures as keyframes. Long GOP, single reference, requested IDR and repeated headers are already present. **Risk** an ordinary I picture may incorrectly clear recovery. | Parse recovery units and configuration. Latch refresh requests through successful handoff. | P1 |
| H7 | **Observed** [NVENC initialization](crates/host-encode/src/nvenc.rs#L209) uses compile-time API versions and some capability checks, with preset and optional-feature retries. No general codec/profile/input-format or driver API compatibility inventory. | Add version and capability checks, record effective settings, keep fallbacks observable. | P2 |

### 2.2 Negotiation and client

| ID | Evidence and consequence | Required correction | Phase |
|---|---|---|---|
| C1 | **Observed** [server selection](crates/host-server/src/server.rs#L555) takes client preference, then advertised HEVC, then H.264 even if absent. No host encoder trial before success. [Client startup](crates/client-app/src/app.rs#L1768) can independently substitute H.264 for the negotiated codec. | Reject empty intersections. Open and validate both ends before committing. Never pass HEVC bytes into an H.264 decoder. | P1 |
| C2 | **Observed** [decoder.rs](crates/client-app/src/decoder.rs#L514) `is_codec_supported()` checks `CoCreateInstance` on a new thread. `supported_codecs()` inserts H.264 when both probes fail. Manager acceptance alone cannot establish active hardware decoding. | Probe real compressed samples through render, label acceleration and memory location separately, cache results off the UI thread. | P4 |
| C3 | **Observed** [ClientHello](crates/client-app/src/app.rs#L1473) hardcodes 2560×1440, DPI 1.0 and refresh equal to requested FPS. Host can echo client dimensions when unknown. Client raises accepted dimensions to at least 640×480. Hello versions are written but neither handshake branch enforces compatibility. | Read actual display data, validate exact configuration, enforce versions before committing. Keep discovery estimates advisory. | P1 |
| C4 | **Observed** [sample pool](crates/client-app/src/decoder.rs#L72) uses COM AddRef/Release return values to decide input reuse. Microsoft reserves those counts for [test purposes](https://learn.microsoft.com/en-us/windows/win32/api/unknwn/nf-unknwn-iunknown-release). | Use allocator return or explicit lifetime contracts. Exercise a transform that retains input across multiple calls. | P1 |
| C5 | **Risk** [GPU output](crates/client-app/src/decoder.rs#L820) queues texture and subresource without the owning sample. Pooled slices may be recycled before presentation. [Renderer copy](crates/client-app/src/renderer.rs#L554) starts at (0,0) despite decoded aperture offsets in the CPU path. | Retain a protected sample lease or copy into an owned surface before release. Carry crop origin on both paths. Compare delayed rendering and nonzero apertures. | P1 |
| C6 | **Observed** [receive path](crates/client-app/src/app.rs#L2085) clears the clean-keyframe wait and advances the frame ID before checking whether keyframe enqueue succeeded. Raw and decoded channels each hold four frames. | Commit receive state after enqueue. Preserve recovery on full queues. Separate compressed reference-chain rules from decoded frame replacement. | P1 |
| C7 | **Observed** [protocol](crates/core-protocol/src/frame.rs#L17) covers H.264 and HEVC only. [Control serialization](crates/core-protocol/src/control.rs#L227) relies on bincode v1 enum ordering. No stream generation for format changes. | Freeze compatibility fixtures and add an explicitly versioned envelope, configuration transaction and epoch. | P4 |

### 2.3 Rate control, transport and product debt

| ID | Evidence and consequence | Required correction | Phase |
|---|---|---|---|
| R1 | **Observed** [config](crates/client-app/src/config.rs#L200) and launcher allow 5–100 Mbps and 30–144 FPS. [Client](crates/client-app/src/app.rs#L1470) sends at least 10,000 kbps, embedded host starts at ≥5,000, [host update](crates/host-server/src/server.rs#L780) clamps 4,000–60,000, [congestion defaults](crates/core-transport/src/congestion.rs#L19) use 8,000–50,000 with a mutable ceiling. Both sides enforce ≥30 FPS. | One limits contract across stored preferences, handshake, adaptation, pacing, encoder and HUD. Test 15 FPS and 2,000 kbps end to end. | P3 |
| R2 | **Observed** [reconfigure](crates/host-server/src/server.rs#L1176) uses absolute −2,000/+3,000 kbps thresholds. WGC uses default update interval. No explicit shared capture admission clock. Encoder FPS metadata and packet pacing alone cannot enforce source cadence. | Proportional hysteresis, monotonic frame admission, independent packet deadlines. | P3 |
| R3 | **Observed** [packetize_into_pool](crates/core-protocol/src/frame.rs#L134) uses the iterator capped at 2,048 fragments. Oversize access units can look complete after truncation. A checked API exists. | Make the pooled path fallible before writing. Reject the entire unit, recover with a smaller clean frame and count the event. | P1 |
| R4 | **Observed** [client stats](crates/client-app/src/app.rs#L2011) send zero jitter/decode/render timing and estimate missing packets as frame gap × 20. HUD reads configured bitrate. [Decoder timestamps](crates/client-app/src/decoder.rs#L960) derive from frame count. | Measure real counters, preserve source time, distinguish unknown from zero and configured from achieved. | P0 |
| R5 | **Observed** [audio](crates/host-server/src/audio_capture.rs) sends 48 kHz stereo PCM16 via a separate send path. 48,000 × 2 × 16 = 1.536 Mbps before headers. No shared wire budget. | Account for audio, repair, control and transport overhead. Qualify Opus for constrained paths. | P5 |
| R6 | **Reported** [project notes](nado_ispravit_dobavit.txt) describe manual reconnect after network loss, request stable 15/30 FPS and a real peer speed test. Host watchdog and client ping exist. [Client session](crates/client-app/src/app.rs#L1591) lacks a complete outage/rejoin state machine. | Add a minimal host-unreachable state, reconnect action, bounded auto-retry and a paced peer-path test. | P5 |
| R7 | **Observed** [clipboard](crates/host-server/src/clipboard.rs#L5) exchanges opt-in text with serial/ack polling on unencrypted UDP. Empty, NUL-containing or >1,100-byte UTF-8 values are skipped. No images or files. Current session control also lacks transport confidentiality. | Preserve opt-in and echo suppression. Gate expansion on authenticated encrypted transport and bounded reliable transfers. | P5 |
| R8 | **Observed** [launcher](crates/client-app/src/launcher.rs#L967) labels H.264 as NVENC. [README](readme.md) contains static test and latency claims. [Loopback tests](crates/client-app/tests/e2e_loopback_stress.rs) use a test host. The [WGC/NVENC test](crates/host-server/src/server.rs#L2031) prints failures and can pass with zero encoded frames. | Separate codec from backend in UI. Require a nonzero valid decode in a dedicated hardware job, report unavailable devices as untested and publish reproducible results. | P0 |
| R9 | **Observed** [host watchdog](crates/host-server/src/server.rs#L906) expires sessions after 2 seconds of inactivity. [Client ping](crates/client-app/src/app.rs#L1677) uses a 1.5-second interval and wall-clock timestamps. Other traffic also refreshes activity. **Risk** limited tolerance to scheduling stalls when other traffic is lost, and unreliable RTT across clock changes. | Use monotonic RTT samples, multiple missed heartbeats and a coordinated liveness policy. Test wall-clock jumps and a static desktop independently of network loss. | P5 |

## 3. Target architecture

### 3.1 Components and ownership

```text
Control    client capabilities + policy <-> versioned session planner <-> host inventory
Host       WGC / DXGI -> admission -> owned surface -> convert / scale -> encode
Send       complete access unit -> checked fragmentation -> deadline-aware pacer
Path       video + repair + audio + input + control share one measured path budget
Receive    reassembly / repair -> ordered access units -> decoder -> latest lease -> present
Feedback   presentation + decoder + receiver metrics -> planner -> rate update or new plan
```

| Boundary | Responsibility | Excluded |
|---|---|---|
| Rust 2021, stable MSVC x64, Cargo workspace | Keep declared Rust 1.87 floor under CI verification. Use `windows` bindings, RAII, typed errors, `tracing`, Tokio for network/control and bounded channels to dedicated media workers. | No mandatory driver SDK or FFmpeg installation on end-user systems. |
| `host-capture` | Monitor topology, output identity, WGC and DXGI sessions, frame timestamps and source leases. Report capture errors separately. | Backend selection and packet construction. |
| `host-encode` | Introduce `types`, `probe`, `convert`, `session` and isolated `nvenc`, `amf`, `vpl`, `mf` modules. Own conversion pools, encoder-specific resource imports, completion and bitstream normalization. | Session endpoints, GUI and socket policy. |
| `host-server` | Extract pure route policy and a session supervisor from `HostServer::run`. Commit immutable active plans. Own cancellation, heartbeat, rate policy and coordinated recovery. | Vendor types, raw COM lifetimes and blocking driver calls on Tokio workers. |
| `core-protocol` | Stable, bounded wire schemas, capability tuples, configuration, media epochs, telemetry units and typed reasons. | Vendor ABI values, adapter addresses, pointers and local handles. |
| `core-transport` | Packet sizing, pacing, path feedback, reassembly, NACK deadlines, generation-scoped history, reliable control and protected transport integration. | Choosing vendor presets. |
| `client-app` | Extract session lifecycle from `spawn_streaming_pipeline`. Probe MFTs on the render adapter, own decoder and renderer leases, track presentation and apply viewport mapping. Keep Winit/egui responsive. | Guessing the received codec or silently changing dimensions. |
| `host-input`, existing audio and clipboard modules | Apply mapping for the committed monitor, release held input on session loss, synchronize audio to source time, enforce per-feature consent. | Blocking video delivery on OS clipboard or audio I/O. |

Pin tested ABI headers and bindings. Load optional vendor runtimes at run time, preserve library handles until all dependent objects are gone, and reject incompatible ABI versions cleanly. Keep `moq-nvenc` where verified. Prefer AMD's C API and Intel VPL C API behind thin checked wrappers. Audit COM apartments, Windows binding versions, ownership transfers and every unsafe boundary. A missing runtime eliminates only its route.

### 3.2 Contract sketch

Names below are proposed interfaces. Values are local unless explicitly serialized. Model **supported combinations** as tuples. Independent codec, resolution and FPS maxima create invalid combinations.

```text
AdapterKey    = (dxgi_luid, device_generation)
OutputKey     = (adapter, output_id, topology_generation)
MediaSpec     = (codec, profile, level, bit_depth, chroma, color, coded_size,
                 visible_rect, fps_num, fps_den, bitstream_format)
Route         = (source, capture_device, transfer, converter, encoder_device,
                 backend, input_format, media_spec, rate_mode, limits)
Capability    = (media_spec, rate_range_kbps, max_access_unit_bytes, recovery_mode,
                 memory_path, acceleration_evidence, reconfigure_mask, confidence)
StreamPlan    = (session_id, epoch, source_rect, rotation, media_spec, video_kbps,
                 audio_mode, packet_budget, recovery_mode)
FrameTicket   = (session_id, epoch, sequence, capture_time_us, deadline, surface_lease)
AccessUnit    = (epoch, sequence, pts_us, duration_us, recovery_kind, config_id, bytes_lease)

Factory.probe(device, request, deadline) -> candidates | reason
Factory.open(route, settings)            -> session + effective_settings | reason
Session.submit(ticket, refresh)          -> accepted(token) | busy(returned_ticket) | error
Session.poll(deadline)                   -> output(unit) | released(token) | pending | drained | error
Session.reconfigure(delta)               -> applied(effective) | reopen | unsupported | error
Session.begin_drain()                    -> draining | error
Session.abort()                          -> retiring
```

- A single owner serializes session mutations. An accepted input transfers its lease until a documented completion or release signal. Output availability and input release may occur independently. A busy result consumes nothing. Allow delayed, skipped and multiple output events. Maintain a token map and per-generation pool.
- Keep allocation capacity distinct from in-flight work. Start with one waiting unsubmitted frame and one active submission where supported. Size actual pools to SDK minimums plus measured overlap. Replace only unsubmitted work or independently displayable decoded output. Acquire send budget before encoding. Expired compressed reference data triggers recovery for the dependent chain.
- No unsynchronized concurrent use of a D3D11 immediate context. Bind each context to an owner or serialize all users, including implicit SDK access. Use an explicit device-manager policy for MFT sharing. No unconditional `unsafe impl Send` for backend sessions. Handle completion on compatible workers. Never hold a session lock while waiting for a GPU, a network send or a UI event.
- Separate `Unsupported`, `Unavailable`, `Busy`, `InvalidConfig`, `DeviceLost`, `TimedOut`, `CorruptOutput` and `Fatal`. Include operation, backend and native error in diagnostics. A supervisor deadline can quarantine a stalled worker. It cannot safely cancel arbitrary native calls or free resources still in use.

### 3.3 Capture, conversion and hybrid routing

1. Enumerate outputs by current display identity, HMONITOR, desktop coordinates, rotation and adapter LUID. Record the **actual** device on the captured texture. Re-resolve on dock, unplug, power transition, topology change, monitor switch and device loss. A LUID is local to the current system lifetime. Never persist it as the sole device identity.
2. Prefer WGC when available and qualified. Respect frame-pool content size, handle resize/recreation and use source QPC time. For DXGI duplication, create the device on the adapter driving the output. Handle access loss, rotation, cursor semantics and protected/unavailable content distinctly. A no-change timeout is normal. Preserve the last owned frame to satisfy a refresh on a static desktop.
3. Admit by monotonic deadline before conversion. Skip early frames and advance past missed intervals without catch-up bursts. A borrowed WGC surface is valid only under its frame lease. A duplication surface becomes invalid on release. Submit a correctly ordered GPU copy or conversion into an owned slot while valid, or complete synchronous consumption in scope. A COM AddRef alone cannot protect recycled pixels.
4. Prefer same device, then proven same-adapter shared resources, then a measured cross-adapter route. A laptop panel on Intel with a discrete NVIDIA GPU should first test local Quick Sync and local hardware MFT. An external display may reverse the ranking. Check actual create/open, synchronization and pixel integrity for each device pair and format. D3D11 shared handles alone provide no general cross-adapter guarantee. Use a validated bridge with bounded waits or reject it. Price staged readback/upload explicitly.
5. Native-size NVIDIA BGRA input remains a candidate. For shared 8-bit 4:2:0 paths, first try D3D11 Video Processor with format and color-space checks, progressive frames, explicit source/destination rectangles, no temporal filters and a real `VideoProcessorBlt` trial. Compare with a compute shader using filtered scaling, a defined chroma siting convention and validated Y/UV plane writes. Probe typed plane views and bind flags. Where unsupported, test intermediate planes plus compatible packing or select another path.
6. SDR baseline uses BT.709 primaries, transfer and matrix, limited range, with explicit RGB source interpretation. Validate black/white levels, saturated colors and small colored text through the actual decoder and shader. Signal matching VUI and Media Foundation attributes. Explicitly tone-map or reject HDR input until qualified. Never label unconverted HDR as SDR.
7. Preserve aspect ratio. Fit to the client and route limits without upscaling by default. Use even NV12 dimensions and chroma-aligned origins. Pad to encoder alignment, signal the visible aperture, initialize padding and honor row pitch. Apply the same crop in CPU and GPU rendering. Map input from the displayed content rectangle through inverse scaling and rotation to physical host coordinates, including negative monitor origins. Ignore letterbox bars.
8. For CPU fallback, downscale before readback where available. Use a bounded staging ring, completion queries, pitch-aware copies and SIMD conversion when necessary. Measure readback stalls and bytes copied. A CPU encoder cannot compensate for missing desktop capture.

## 4. Encoder and decoder profiles

**Common baseline.** Progressive SDR, no B-frame reordering, no lookahead, no unbounded buffering. Start with CBR or a constrained low-delay mode, a one-frame VBV target where supported and a bounded refresh size. Measure actual bitrate peaks, queue delay and quality. Re-enable AQ, multipass or slower presets only when they improve quality within the same latency, power and bandwidth budgets. Require a proven clean refresh path, including reopen if necessary.

| Route | Implementation contract | Qualification and recovery |
|---|---|---|
| NVIDIA NVENC | Check `NvEncodeAPIGetMaxSupportedVersion`, codec GUIDs, profiles, formats and caps. Keep D3D11 resource registration, P1 ultra-low-latency baseline, repeated headers and forced IDR. Compare current quarter-resolution multipass and AQ with single pass. | Register stable owned slots once and map/unmap per use. Test dynamic rate updates. Compare isolated synchronous operation with Windows async events when supported. Follow the [SDK I/O buffer guidance and DirectX threading warning](https://docs.nvidia.com/video-technologies/video-codec-sdk/13.1/nvenc-video-encoder-api-prog-guide/index.html) including ≥4 + B-frame count buffers for async mode. Prevent overlapping DXGI acquisition and NVENC bitstream access on the same DirectX device across threads. |
| AMD AMF | Initialize an AMF context on the selected D3D11 device. Wrap compatible DX11 surfaces. Query component caps and supported properties per AVC/HEVC implementation. Set usage first, then explicit overrides. Trial ultra-low latency and low latency with CBR or latency-constrained VBR. | Handle `AMF_INPUT_FULL` without losing the input. Poll `QueryOutput`, handle `AMF_REPEAT` without spinning, drain to EOF. Check codec-specific IDR and parameter-set insertion on the wire. Measure preanalysis, B-picture and rate settings actually applied. |
| Intel Quick Sync via VPL | Load the dispatcher with `MFXLoad`, filter hardware and D3D11 implementations, match the selected device and bind it before initialization. Use `Query`, `QueryIOSurf`, video-memory surfaces and `GetVideoParam`. Start with `GopRefDist=1`, `AsyncDepth=1` and a low-delay rate mode. | Map `EncodeFrameAsync` plus sync points to tickets. Distinguish device busy, more data, insufficient buffer and device loss. Honor surface locks. Check adjusted parameters and reset support. Test older Intel runtimes separately. Let MFT compete where VPL is absent. |
| Windows hardware MFT | Enumerate video encoders with `MFTEnum2`, `MFT_ENUM_FLAG_HARDWARE` and `MFT_ENUM_ADAPTER_LUID`. Check returned count. For older systems use `MFTEnumEx` with independently verified device binding. Activate candidates, inspect `MF_SA_D3D11_AWARE`, bind an `IMFDXGIDeviceManager` when supported and test NV12 DXGI samples. | Set `MF_TRANSFORM_ASYNC_UNLOCK`, drive start, input credits, output, drain and flush via events. Respect stream IDs, buffer allocation flags, stream changes and shutdown. Probe `ICodecAPI` low latency, bitrate, B-frames and forced keyframes individually. Reject unusable paths. A wrapper over the same failed engine may share its failure. |
| Microsoft software H.264 | Explicitly activate `CLSID_CMSH264EncoderMFT` when installed. Set H.264 output type before NV12 input. Read sequence headers, handle synchronous backpressure and supply sample times in 100 ns units. | Start small, measure CPU contention including audio and input, reduce pixels or cadence before overload. Missing media components must produce an actionable unsupported result. |
| Cisco OpenH264 evaluation | Compare screen-content real-time mode, I420 conversion, rate control, thread count, frame skipping and forced intra behavior against the Microsoft path. | Require measured coverage or quality benefits, packaging tests and separate review of source and Cisco binary terms. No automatic download or mandatory dependency. |

### 4.1 Client proof and presentation

- Probe on the intended render adapter with a known-good sequence containing headers, random access, predicted frames and a second refresh. Configure input/output, exercise the D3D manager, verify returned subtype, dimensions, aperture, subresource and actual presentation. Test CPU output independently. Handle optional HEVC components and missing Windows media features.
- Keep `acceleration = verified_hardware | verified_software | unknown` independent of `delivery = same_device_texture | shared_texture | cpu_upload`. Require corroborating decoder/driver evidence or isolated GPU video-decode traces for verified hardware. DXGI output proves texture delivery. A software transform can use DXVA internally. Rank unknown cases by measured performance and label them honestly.
- Use tracked allocation where the sample type supports it, or transfer ownership without premature reuse. Hold the output sample until GPU consumption is ordered and safe, or use a renderer-owned copy. Recreate decoder and renderer resources together on generation changes. Bound decoded output to the newest presentable lease, and observe actual swap-chain presentation.

### 4.2 Codec progression

| Order | Wire contract | Activation condition |
|---|---|---|
| 1 | H.264 AVC, 8-bit 4:2:0, common profile/level, Annex B access units, SPS/PPS + IDR | Default compatibility candidate. Verify encoder and decoder for the exact size, rate and recovery behavior. |
| 2 | HEVC Main, 8-bit 4:2:0, Annex B, VPS/SPS/PPS + IDR | Preserve current qualified HEVC routes. Prefer at constrained bitrate only when measured quality and decode time justify it. |
| 3 | AV1 Main, 8-bit 4:2:0, bounded low-overhead OBU temporal units with sequence header and independently decodable key frame | Separate parser, packetization fixtures, refresh logic and client output proof. Require qualified hardware on both ends initially. |
| 4 | Optional 4:4:4 desktop mode with a supported codec-specific profile and separate surfaces/shaders | Validate chroma retention end to end using colored glyphs. NV12 cannot carry 4:4:4. Gate separately from bit depth, AV1 and HDR. |

Normalize backend-specific sequence headers, length-prefixed NALs and in-band parameter sets at the encoder boundary. Validate actual bitstream properties against the plan. Recovery for AVC/HEVC initially requires IDR plus applicable headers. A generic intra flag is insufficient. Assign wire IDs only to complete emitted units so intentionally skipped inputs create no false packet loss.

## 5. Capability discovery, selection and session protocol

### 5.1 Evidence ladder and selection

1. **Inventory** local adapters, display topology, OS/build, driver/runtime versions, codec components and power state. Vendor matrices prune unlikely candidates. Keep startup independent of full benchmarks.
2. **Query** exact codec/profile/level, dimensions, format, alignments, throughput bounds, reference structure, rate ranges and recovery controls. Avoid Cartesian products of unrelated maxima.
3. **Prove** the best plausible routes with synthetic frames through the real resource path. Require open, valid output, clean refresh, changed pixels, drain and teardown. Validate reconfiguration if advertised. Separate deterministic unsupported results from contention, session exhaustion and temporary device failures.
4. **Measure** top viable candidates with the same content and load. Run extended tests on demand or while idle. Cache by local device fingerprint, driver/runtime, OS, power class, capture path, format tuple, implementation version and benchmark version. Invalidate on relevant changes or repeated failure. Revalidate live binding at open. Expire transient failures with backoff.
5. **Filter** by the intersection of host routes, client decode/presentation tuples, path budget and user policy. Eliminate routes failing correctness, sustained cadence or recovery. A soft preference ranks viable plans. A strict override returns a specific reason if unavailable.
6. **Rank** feasible plans by requested quality and interaction mode, p95/p99 end-to-end delay, deadline misses, quality at equal wire rate, copy cost and power. Use same-device native hardware as an initial tie-breaker, then local hardware MFT, proven transfer paths and software. Allow a faster qualified MFT to win. Avoid waking a discrete GPU on battery for marginal gains. Require a sustained advantage before switching.

### 5.2 Versioned configuration transaction

- Freeze v1 discriminants and golden bytes. Before introducing new messages, reject incompatible hello versions and invalid dimensions/rates. For v1 use a verified common tuple with the existing schema or fail cleanly. Close and renegotiate on incompatible changes. Never append fields to a deployed positional layout and assume old readers will skip them.
- Use an explicit new-version discriminator, bounded lengths/counts and stable numeric IDs. Version negotiation precedes version-specific decoding. Keep large capabilities on a bounded reliable control channel. Session IDs isolate connections. Monotonically increasing stream epochs isolate configurations within a session.
- The following messages describe semantics. Define and test exact encodings before implementation. Retry transactions idempotently by session, transaction ID and epoch. One pending configuration per session.

| Step | Sender and action | Failure behavior |
|---|---|---|
| Offer | Client sends supported tuples, display/viewport constraints, requested limits, preferences, feature bits and maximum unit size. | Return `VersionMismatch` or `NoCommonMode` with bounded reasons. |
| Prepare | Host resolves output, proves or reserves the route, validates emitted configuration and proposes an exact `StreamPlan` plus configuration ID. | Retry a lower-ranked plan within a setup deadline. Never announce success for a failed open. |
| Ready | Client prepares the exact decoder and render resources. It accepts that proposal or rejects with a reason. | Remove that tuple for this attempt. Preserve the active epoch if viable. |
| Commit | Host commits, client acknowledges, then host releases media for the new epoch starting with configuration and a clean refresh. Client confirms first decoded/presented frame. | Reissue missing control acknowledgements. Request another refresh if media was lost. On timeout roll back via a fresh epoch or end with a reason. |
| Active | Scope frame IDs, repair history, stats, input mapping and refresh requests to the committed generation. | Ignore late packets, completions and duplicate acknowledgements from retired generations. |

In-place bitrate changes require confirmed effective settings. Changes to profile, codec, color, resolution, source geometry or decoder state require the transaction. An internal backend restart may preserve the epoch only with identical wire configuration, continuous numbering, invalidated stale work and a fresh random-access point. Where hardware allows only one session, use bounded stop/reopen and reprobe the previous plan on failure.

### 5.3 Runtime failure policy

Initial controlled-LAN test budgets use a 500 ms heartbeat, a suspect state after three missed replies with no other valid peer traffic and expiry after six. Target a fresh decoded frame within 500 ms of an isolated loss and within 3 seconds of a warm route change. Cap automatic reconnect at five attempts per outage with delays of 0.5, 1, 2, 4 and 8 seconds plus jitter. Reset the retry count after stable streaming. Keep a manual retry available. Validate these proposed values under sleep, load and high RTT before setting defaults.

| Trigger | Required action | Exit evidence |
|---|---|---|
| Encoder busy, send queue aging | Coalesce unsubmitted frames. Bound waits and retry retained input only while useful. Never accumulate latency to meet a frame counter. | Queue age falls within budget. |
| Loss, oversized unit or failed enqueue | Repair only if predicted arrival precedes playout deadline. Otherwise discard dependent units, coalesce refresh requests and retain recovery state until clean input is accepted and decoded. Back off repeat oversized IDRs by reducing rate/size. | First clean decoded frame and valid subsequent predicted frame. |
| Rate update rejected | Keep last applied settings. Try a supported mode or controlled reopen. Do not report the failed target as active. | Read-back or measured effective rate. |
| Device removed, capture access lost, output changed | Pause admission, retire old generation, release resources safely, enumerate outputs again and retry the same format on a healthy path. Recompute input mapping. | First presentation from the intended display with aligned pointer. |
| Persistent backend or decoder failure | Cool down the failing route. Try same-format alternate route, lower pixel rate, common H.264 and an affordable CPU path. Re-negotiate changed tuples. Limit attempts per outage. | Working committed route or explicit failure, no infinite restart loop. |
| No valid heartbeat or session expiry | Distinguish a static desktop from a dead peer. Show one host-unreachable state and Reconnect. Stop stale input, release held keys/buttons, cancel workers and clear queued session data. Retry with capped jittered backoff and fresh handshake. Respect manual disconnect. | Fresh session, no stale input or clipboard replay. |

## 6. Low-spec modes, network and clipboard

### 6.1 Rate and resolution policy

Treat these as **starting trials** for active content. Rates are video payload targets in decimal kbps. Preserve aspect ratio and use the smallest reduction that satisfies deadlines.

| Situation | First trials | Adaptation priority |
|---|---|---|
| CPU fallback or severely constrained notebook | 960×540 at 15–30 FPS, 1,000–3,000 kbps | Reduce pixel rate early, protect input and audio, test 720p only with headroom. |
| Older integrated graphics or battery-saving | 1280×720 at 30, then 60 FPS, 2,000–8,000 kbps | Prefer local hardware. Compare HEVC decode cost with H.264. |
| General desktop or mixed hardware | 1920×1080 at 30–60 FPS, 5,000–20,000 kbps | Preserve text detail for desktop work. Lower FPS before resolution if motion is secondary. |
| High-refresh gaming or modern workstation | 1080p60–144 or 1440p60–120, 12,000–60,000 kbps | Preserve motion cadence and p99 latency. Trade resolution before growing queues. Test higher modes separately. |

- Store policy in integer kbps and rational FPS. Migrate existing Mbps preferences once. Derive a single effective range from user ceiling, route, peer and path. If the route minimum exceeds the ceiling, replan. Return the applied values to both peers. Test 1/2/5/8/10/60/100 Mbps, 15/30/60/120/144 FPS, fractional refresh and out-of-range values.
- Budget video from sustainable **wire** goodput after reserving audio, input/control, repair, packet overhead and measured headroom. Validate payload size against path MTU including protection overhead. Use checked packet counts and byte limits before allocation. Prioritize input and time-sensitive audio. Prevent retransmits or clipboard transfers from starving video.
- Add a cancellable, paced host-to-client capacity trial with receiver reports, optional reverse-path check and a strict duration/byte cap. Increase rate in steps, stop on rising queue delay or loss, and report a conservative sustainable rate with uncertainty. Use the actual peer path. Continue passive adjustment during streaming.
- Drive rate control from measured delivery, RTT inflation, jitter, late packets, repair cost and loss. Distinguish network congestion from encode/decode overload. Reduce quickly on persistent misses, increase slowly after stable windows, and use relative thresholds plus a cooldown. Keep one authority for congestion control if the underlying transport already supplies it.
- Compare low-delay Opus with existing PCM under the same wire budget. Measure packet duration, codec delay, CPU, loss concealment and A/V drift. Keep PCM where it fits. Negotiate audio explicitly.

### 6.2 Protected transport and clipboard

Current UDP payloads lack confidentiality. Treat this as a release constraint for untrusted networks. Keep clipboard disabled by default on both ends. Preserve text-only behavior during encoder migration.

- Evaluate a maintained authenticated transport with reliable control streams and deadline-sensitive datagrams, including QUIC DATAGRAM. Benchmark against the existing paced UDP path for setup, jitter, throughput, loss recovery, CPU and input delay. Validate peer identity, downgrade behavior, session isolation and bounded memory. Never silently downgrade a protected session.
- After protection is qualified, move text to a separate bounded reliable stream. Preserve explicit two-sided enablement, no initial clipboard upload, sequence deduplication and echo suppression. Handle concurrent edits, cancellation, Unicode and clipboard contention. Never log payloads.
- Treat images and files as separately negotiated opt-in features with size limits, backpressure, integrity checks, cancellation and explicit file acceptance. Defer implementation until protected text passes. Do not enlarge a single UDP datagram to support them.

## 7. Qualification and observability

### 7.1 Measurement contract

- Tag each frame locally with session, epoch, capture sequence and emitted unit ID. Record source time, admission, GPU copy/conversion completion, submission, encoded bytes ready, first/last send, receipt, reassembly, decoder input/output, render submission and presentation. Distinguish CPU call duration from actual GPU completion. Carry monotonic source PTS through skips and reconfiguration.
- Use QPC-based local clocks, disjoint-aware GPU timestamp queries where valid, ETW/GPUView and PresentMon. Do not subtract raw clocks across machines. Report RTT independently. Validate glass-to-glass with an external high-speed camera or a calibrated synchronized method with uncertainty. Measure input-to-photon separately. Do not sum unrelated stage percentiles.
- Report p50/p95/p99, sample count, worst stall, queue age, missed deadlines, intentional skips, dropped units by reason, refresh size/time, effective FPS, payload and wire bitrate, CPU/GPU utilization, video engine evidence, copy bytes, working set, VRAM and power. Record build, drivers, topology, power profile, codec parameters and path conditions. Keep sensitive content out of traces.
- Compare identical deterministic text/scrolling, cursor, motion, scene-cut and static-to-motion sequences. Warm up 10 seconds, capture ≥60 seconds per run, repeat ≥3 times per tuple, then run a 30-minute thermal and resource soak on release candidates. Separate cold open and recovery tests. Match wire rate and resolution for quality comparisons. Use luma/chroma error, SSIM, text-edge crops and visual inspection. Keep frame-aligned originals.

### 7.2 Proposed promotion gates

Let **T = 1,000 / target FPS** milliseconds. These are engineering thresholds for controlled runs. Record exceptions and revise only with supporting traces.

| Dimension | Pass condition |
|---|---|
| Correctness | All compatibility fixtures pass. Zero wrong-codec, stale-epoch, partial-unit or recycled-surface presentations. Recovery decodes from a fresh decoder. Color, aperture and pointer fixtures pass. |
| Steady load | On an uncongested local path with changing content at target cadence, present ≥98% of target frames. Host admission-to-unit-ready and client complete-unit-to-decoded p95 each ≤T. Waiting-frame age p99 ≤T per media queue. Reject growing queues. |
| NVIDIA regression | Same device, power, content and path. Compare against P0. Investigate p95/p99 regressions exceeding the greater of 5% or 0.5 ms. Block default promotion on confirmed unexplained regressions, loss of text fidelity or new CPU readback. |
| Recovery | Inject loss of a refresh, full queues, rate rejection, codec rejection, duplicate control, monitor changes, device reset and link outage. Recover or return a typed failure within declared deadlines. Check held input, resource retirement and stale packet rejection. |
| Resource stability | After warm-up, no monotonic growth of handles, registrations, leases, worker count or GPU memory. Verify bounded queues and allocations through 100 open/close or switch cycles. |
| Reproducibility | Archive settings, revision, hardware/driver IDs, raw samples and summaries. Label untested hardware explicitly. A mocked pass cannot certify a driver. |

Minimum lab coverage includes NVIDIA-only, AMD discrete and APU, Intel integrated and discrete where available, Intel + NVIDIA hybrid on internal and external displays, a device without usable hardware encode, CPU-only decode, missing HEVC components and a low-power notebook on AC and battery. Exercise both capture APIs, portrait and mixed-DPI displays, odd source sizes, static content, 1088-coded/1080-visible and nonzero apertures. Include clean LAN, constrained bandwidth, RTT variation, loss, reordering, duplication, MTU reduction and disconnect/reconnect. Keep software-only CI deterministic. Mark hardware rows pending until run.

## 8. Delivery plan

Each row is a milestone. Split changes into independently testable reviews. Preserve the previous working path behind a reversible selector until the new one qualifies. Work on one milestone at a time unless explicitly requested otherwise.

### Checkpoint — P4 in progress, 2026-12-13

| Area | Implemented and verified locally | Remaining evidence or work |
|---|---|---|
| Host | [Encoder pipeline](crates/host-encode/src/pipeline.rs) checks refresh output before accepting newly opened native BGRA and scaled NV12 routes. D3D11 tests exercise failure and fallback with test encoders. Video Processor and compute conversion run on Intel. | NVENC remains the only production encoder. Verify native, 540p and 720p refresh on NVIDIA with both capture backends. Intel conversion results establish no encoding capability. |
| Client | [Decoder probes](crates/client-app/src/decoder/probe.rs) cache delivery paths per renderer. New profiles use Auto. Existing profiles preserve explicit preferences. The 320×240 fixture supplies a warm decode-call median and output checks. | Measure full-size throughput, latency tails and presentation. Texture delivery alone leaves acceleration unknown. |
| Startup | [Client negotiation](crates/client-app/src/app/handshake.rs) retains v1 wire layouts. A rejected decoder open removes the selected codec and requests a fresh session on the same ports. UDP loopback covers delayed replies, cancellation, exhaustion, legacy settings and forced HEVC rejection followed by real Windows H.264 output. | v1 releases are best effort. Host media can start before client readiness. No live codec switch, transactional rollback or stream epoch exists yet. |

**Original P4 proposal.** Start with §5.2 wire fixtures and a pure state machine for version selection, prepare, ready, commit and acknowledgment. Exercise duplicate, delayed, rejected and lost messages before connecting the endpoints. Keep v1 startup as a compatibility path. Gate v2 media and repair history by committed epoch and validate the first displayed refresh on each capture backend.

| Phase | Prerequisite | Implementation sequence | Exit gate |
|---|---|---|---|
| P0 — Evidence | Baseline revision | Capture v1 byte fixtures and release builds. Add stage tracing, real feedback counters and a repeatable content source. Record current WGC/DXGI NVENC H.264 and HEVC results. Correct misleading UI/README labels and isolate unrelated test failures. | Reproducible NVIDIA baseline or explicit unmeasured rows. Separate mock, loopback and real-device results. |
| P1 — Correctness | P0 instrumentation | Fix checked pooled packetization and clean-keyframe state. Replace COM count polling. Protect decoder output and honor crop. Validate v1 hello versions, real display dimensions and both peers' codec availability. Preflight NVENC before accepting. | Test 2,048 fragments and one byte over, full queue on IDR, retained samples, unknown version, unavailable host HEVC, empty intersection and mismatched decoder. No silent substitution. |
| P2 — Ownership and NVENC | P1 | Build fake async backend and state-machine tests. Extract factories, planner, frame leases and worker. Port NVENC to one lifecycle path. Preserve existing native BGRA route. Add version/cap probes and failure classification. | Idle host consumes no encoder session. Busy, delayed release, reconfigure and reset tests pass. Compare blocking and event-driven implementations on real NVIDIA hardware. |
| P3 — GPU preprocessing and rate policy | P2 | Implement reference conversion fixtures, D3D11 processor and compute candidates. Add scaling, input geometry, source admission, unified limits and relative rate control. Keep new modes opt-in until negotiation supports them. | 540p15 at 2,000 kbps video and 720p30 from a larger display. Validate cadence, color, cursor corners, padding and no unintended readback. |
| P4 — End-to-end planning | P2–P3 | Add client proof, route cache, pure scoring tests and versioned prepare/commit. Scope media and repair by epoch. Prove H.264 and HEVC transitions with forced failures. | Old/new peer matrix, reordered messages, failed prepare, fallback and restart pass. First committed refresh displays correctly on both capture paths. |
| P5 — Session resilience | P4 | First deliver reconnect, stale-state cleanup, path measurement and shared wire budget. Separately evaluate protected transport and Opus. Migrate opt-in text only after protection qualifies. | Outage under active and static content, explicit disconnect, constrained path and privacy tests pass. Track protected transport and audio experiments independently of encoder enablement. |
| P6 — Windows coverage | P4 and P5 lifecycle | Implement async hardware MFT and synchronous Microsoft H.264 separately. Add CPU staging/conversion and missing-runtime handling. Run the OpenH264 comparison only against demonstrated gaps. | Connect without NVIDIA, with unavailable hardware MFT and with software-only encode. Bound CPU load. Verify a clean failure if no route exists. |
| P7 — Native AMD and Intel | P6 common harness | Integrate AMF AVC, then VPL AVC as separate changes. Qualify HEVC for each. Compare native and MFT per device, including load, battery and reconfiguration. | Real AMD and Intel results for every enabled default. Missing driver, busy engine, retained input and rejected reset all recover. |
| P8 — Hybrid routing and rollout | P7 | Add validated transfer paths only where local routes fail or lose on measurements. Exercise dock changes, unplug, monitor switching, sleep/wake and driver recovery. Promote Auto per qualified class. | Complete applicable lab matrix and soak gates. No stale surfaces or GPU wakeups without a measured reason. Publish supported combinations and rollback procedure. |
| P9 — Optional Windows media extensions | P8 | Evaluate AV1, then independent 4:4:4 profiles. Evaluate images/files separately after protected clipboard qualification. | Each feature needs its own compatibility, quality, latency, recovery and packaging results. Keep disabled when evidence is missing. |

**Verification for future implementation changes.** Run affected crate tests first. On Windows run the following baseline commands, then targeted integration tests and the hardware matrix on suitable hosts. Record toolchain and exact failures. Isolate tests requiring a real desktop, input injection or special hardware. Until the hardware smoke test asserts usable output, inspect its captured count explicitly and classify zero output as unverified.

```powershell
cargo test --workspace --lib
cargo test -p client-app --lib real_ -- --ignored --test-threads=1
cargo test -p host-encode --lib processor:: -- --ignored --test-threads=1
cargo test -p host-encode --test d3d11_pipeline -- --ignored --skip nvenc_scaled --test-threads=1
# Additional NVIDIA checks
cargo test -p host-encode --test d3d11_pipeline nvenc_scaled -- --ignored
cargo test -p host-server --lib test_wgc_nvenc_pipeline -- --ignored --nocapture
cargo test -p core-transport --test transport_stress
cargo test -p client-app --test e2e_loopback_stress --test video_baseline
cargo build --release -p client-app -p host-server
```

**Rollback.** Disable the affected route or optional feature, invalidate its cached qualification and negotiate the previous compatible plan. Keep existing preferences readable. Never roll back to an incompatible media format or silently weaken negotiated transport protection.

## 9. Reference implementation map

Use the linked mechanisms as design inputs. Resolve moving branches to a specific revision during implementation. SDK contracts take precedence over sample assumptions. Parsec is a product documentation reference.

| Source | Mechanism to adapt or verify |
|---|---|
| Sunshine [video selection](https://github.com/LizardByte/Sunshine/blob/master/src/video.cpp), [Windows VRAM processing](https://github.com/LizardByte/Sunshine/blob/master/src/platform/windows/display_vram.cpp), [configuration](https://docs.lizardbyte.dev/projects/sunshine/master/md_docs_2configuration.html?lng=en) | Study live encoder probing, unavailable displays, validation before preference, GPU conversion and per-vendor tuning. Translate knobs into benchmark candidates. |
| Moonlight [Qt decoder](https://github.com/moonlight-stream/moonlight-qt/blob/master/app/streaming/video/ffmpeg.cpp) and [common depacketizer](https://github.com/moonlight-stream/moonlight-common-c/blob/master/src/VideoDepacketizer.c) | Adapt test-frame startup, decoder fallback, frame pacing, loss-of-reference handling and IDR requests. Preserve Remote-Ward wire semantics. |
| RustDesk [codec policy](https://github.com/rustdesk/rustdesk/blob/master/libs/scrap/src/common/codec.rs) and [hwcodec](https://github.com/rustdesk-org/hwcodec) | Compare Rust capability negotiation, driver checks and RAM/VRAM fallback. Use its FFmpeg approach as a comparison for packaging, portability and copy costs. |
| Chromium [Windows Media Foundation encoder](https://chromium.googlesource.com/chromium/src/+/main/media/gpu/windows/media_foundation_video_encode_accelerator_win.cc) | Study pending input queues, event credits, buffer ownership, rate updates, driver workarounds and drain sequencing. Port only reproducible fixes with regression tests. |
| Parsec [stream statistics](https://support.parsec.app/hc/en-us/articles/32381603663636-Stream-Overlay-Stats-and-Logging) | Separate encode, decode, network RTT, decoder type and frame-budget warnings in opt-in diagnostics. Define local metric boundaries precisely. |
| NVIDIA [SDK and samples](https://developer.nvidia.com/video-codec-sdk), [NVENC API guide](https://docs.nvidia.com/video-technologies/video-codec-sdk/13.1/nvenc-video-encoder-api-prog-guide/index.html), [support matrix](https://developer.nvidia.com/video-encode-decode-support-matrix) | Inspect DirectX resource registration, completion events, capability queries, low-delay presets, reconfiguration and driver compatibility. |
| AMD [SimpleEncoderC](https://github.com/GPUOpen-LibrariesAndSDKs/AMF/blob/master/amf/public/samples/SamplesC/SimpleEncoderC/SimpleEncoderC.c), [AVC](https://github.com/GPUOpen-LibrariesAndSDKs/AMF/blob/master/amf/doc/AMF_Video_Encode_API.md), [HEVC](https://github.com/GPUOpen-LibrariesAndSDKs/AMF/blob/master/amf/doc/AMF_Video_Encode_HEVC_API.md), [GPU/APU table](https://github.com/GPUOpen-LibrariesAndSDKs/AMF/wiki/GPU-and-APU-HW-Features-and-Support) | Adapt the C vtable lifetime, DX11 context, usage-dependent properties, backpressure and output polling. Check encode separately from decode on each SKU. |
| Intel [libvpl](https://github.com/intel/libvpl), [hello-encode](https://github.com/intel/libvpl/tree/main/examples/api2x/hello-encode), [VideoENCODE](https://intel.github.io/libvpl/latest/API_ref/VPL_func_vid_encode.html), [streaming guidance](https://intel.github.io/libvpl/latest/appendix/VPL_apnds_c.html) | Verify dispatcher/runtime split, implementation filters, surface pools, sync points, low-delay settings and effective parameters before reset. |
| Microsoft [WGC](https://learn.microsoft.com/en-us/windows/apps/develop/media-authoring-processing/screen-capture), [duplication sample](https://github.com/microsoft/Windows-classic-samples/blob/main/Samples/DXGIDesktopDuplication/cpp/DuplicationManager.cpp), [DuplicateOutput](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutput1-duplicateoutput), [ReleaseFrame](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutputduplication-releaseframe) | Enforce content size, frame pool recycling, adapter affinity and surface validity across acquire/release. |
| Microsoft [D3D11 multithreading](https://learn.microsoft.com/en-us/windows/win32/direct3d11/overviews-direct3d-11-render-multi-thread-intro), [format conversion](https://learn.microsoft.com/en-us/windows/win32/api/d3d11_1/nf-d3d11_1-id3d11videoprocessorenumerator1-checkvideoprocessorformatconversion), [DXGI formats](https://learn.microsoft.com/en-us/windows/win32/api/dxgiformat/ne-dxgiformat-dxgi_format), [keyed mutex](https://learn.microsoft.com/en-us/windows/win32/api/dxgi/nf-dxgi-idxgikeyedmutex-acquiresync) | Validate context serialization, color-space pairs, plane layout, pitch, shared resource timeout and abandonment handling. |
| Microsoft [MFTEnum2](https://learn.microsoft.com/en-us/windows/win32/api/mfapi/nf-mfapi-mftenum2), [async transforms](https://learn.microsoft.com/en-us/windows/win32/medfound/asynchronous-mfts), [D3D-aware transforms](https://learn.microsoft.com/en-us/windows/win32/medfound/direct3d-aware-mfts), [H.264 encoder](https://learn.microsoft.com/en-us/windows/win32/medfound/h-264-video-encoder) | Implement per-adapter enumeration, async lifecycle, device-manager binding, type ordering and sequence-header extraction. |
| Microsoft [D3D11 decoding](https://learn.microsoft.com/en-us/windows/win32/medfound/supporting-direct3d-11-video-decoding-in-media-foundation), [ProcessInput](https://learn.microsoft.com/en-us/windows/win32/api/mftransform/nf-mftransform-imftransform-processinput), [tracked samples](https://learn.microsoft.com/en-us/windows/win32/api/mfidl/nn-mfidl-imftrackedsample) | Verify DXVA negotiation, retained inputs, allocator callbacks and sample lifetime. |
| Cisco [OpenH264](https://github.com/cisco/openh264), [binary terms](https://www.openh264.org/BINARY_LICENSE.txt), [FAQ](https://www.openh264.org/faq.html) and AOMedia [AV1 specification](https://aomediacodec.github.io/av1-spec/av1-spec.pdf) | Assess I420 CPU fallback and distribution constraints. Use the approved AV1 syntax for temporal units, sequence headers and random access. |
| IETF [UDP usage](https://www.rfc-editor.org/rfc/rfc8085), [interactive congestion control](https://www.rfc-editor.org/rfc/rfc8836.html), [Opus](https://www.rfc-editor.org/rfc/rfc6716), [QUIC TLS](https://www.rfc-editor.org/rfc/rfc9001.html) and [QUIC DATAGRAM](https://www.rfc-editor.org/rfc/rfc9221.html) | Derive path sizing and shared budgets. Compare reliable streams plus unreliable media, delivery deadlines and audio overhead. |
| [GPUView traces](https://learn.microsoft.com/en-us/windows-hardware/drivers/display/generating-a-trace-for-gpuview) and [PresentMon](https://github.com/GameTechDev/PresentMon) | Correlate GPU execution, device stalls and swap-chain presentation with local frame IDs. Keep hardware evidence alongside application counters. |

## 10. Deferred backlog — low priority, out of scope

**Do not spend agent budget on this section without an explicit new request.** No preliminary implementation, portability abstractions, dependency changes, platform probes, CI jobs or research tasks for these items. They are outside P0–P9 and impose no requirements on the Windows design.

- Linux host or client, Wayland/PipeWire, X11, VA-API and Linux-specific GPU interop.
- Android client connecting to Windows, Android host streaming to a PC and mobile-to-mobile sessions.
- macOS, iOS, browser clients, generic cross-platform media frameworks and platform parity work.
- Multi-viewer sessions, cloud relays, fleet orchestration and unrelated product expansion.

## Итоги аудита Windows

Нумерация P1–P3 ниже относится к списку исправлений аудита. В отдельных пунктах эти решения обновляют историческое описание выше. [Карта изменений и проверок](docs/implementation-report.md).

## Реализация P1

- На хосте хранится собственная копия последней текстуры. Запрос обновления при статичном рабочем столе обрабатывает supervisor. Поток кодировщика получает только собственные поверхности.
- Клиент ждёт опоздавшие опорные кадры до 50 мс, максимум 8 кадров. После истечения окна запрашивает IDR. Таймауты клиента и хоста составляют 12 и 15 с. Пять попыток переподключения сбрасываются только после показа видео.
- Системный звук передаётся в стерео при 160 кбит/с, микрофон в моно при 64 кбит/с. Оба направления используют Opus LowDelay, VBR, 48 кГц, пакеты по 10 мс. Бюджет видео уменьшается на стоимость включённых аудиопотоков с заголовками. Начальная буферизация 20 мс с ограничением ожидания 15 мс. Для сборки libopus нужен CMake. Обновлять обе стороны вместе.

## Реализация P2

- Noise NNpsk0 через snow, новый эфемерный обмен перед ClientHello. Отдельные счётчики и окна повторов для управления и медиа, открытый режим отсутствует. Внешний ключ сохраняет формат 64-битного токена. Хеширование до 32 байт не увеличивает его энтропию. Маяки и STUN не передают содержимое сеанса.
- SudoVDA сохраняет локальный снимок Win32 перед сменой режима. При ошибке восстановления виртуальный монитор остаётся активным. После abort следующий запуск восстанавливает снимок и удаляет монитор с GUID Remote-Ward.
- Launcher и HKCU Run работают с правами пользователя. Установка драйверов остаётся отдельной операцией администратора.

## Реализация P3

- Для H.264 фабрики проверяются реальным ключевым кадром в порядке NVENC → аппаратный MFT → программный MFT Microsoft. Переменная `REMOTE_WARD_ENCODER` ограничивает выбор. MFT работает в отдельном потоке COM MTA и получает NV12 через промежуточную текстуру с чтением на CPU. Это позволяет обслуживать устройства без общего DXGI-менеджера ценой дополнительного копирования. Поддержка HEVC сохраняется в NVENC.
- До кодирования можно заменить только ещё не взятое в работу задание. Запрос IDR переходит к новому заданию. В очереди сетевой отправки хранятся четыре последних кадра. Потеря зависимости вызывает запрос IDR. При смене сеанса ключ для медиа привязывается к новому идентификатору до публикации этого идентификатора.
- Хост разделён на модули сеанса, управления, наблюдения за захватом и обнаружения. Клиент разделяет обработку окна, ввод, время жизни сеанса и интерфейс вкладок. Владельцы хранят дескрипторы потоков и задач. Остановка нативного кодировщика ограничивает ожидание 250 мс, после чего старое поколение уже не может публиковать кадры.
- Проверка полосы использует защищённый UDP-канал управления до создания сеанса. Клиент запрашивает по одной ступени 1–100 Мбит/с по 360 мс. При потерях свыше 2% или скорости ниже 90% цели дальнейший рост прекращается. Ориентир для битрейта составляет 80% результата с округлением вниз до целого Мбит/с и минимумом 1 Мбит/с. Если первая ступень не проходит проверку, рекомендация не выдаётся. Измеряется направление от хоста к клиенту.
- В Windows CI выполняются форматирование, Clippy и библиотечные тесты. Проверки с реальным рабочим столом и оборудованием запускаются отдельно.

## Стабилизация после P3

- Активность управления и показ видео контролируются отдельно. Клиент посылает Ping раз в секунду и предупреждает о потере связи через 3 с без Pong. После 5 с без нового изображения клиент запрашивает снимок. После 8 с он переходит к восстановлению видео и отбрасывает запоздавшие кадры. Если за 12 с изображение не обновилось, запускается ограниченное переподключение. При ограничении FPS хост один раз досылает последнюю отложенную текстуру после паузы. Запрос ключевого кадра имеет приоритет.
- Для стандартного порта видео сохранён прежний формат ServerHello. Для другого порта в конце защищённого ответа передаются метка `VP` и номер UDP-порта в сетевом порядке байтов. Сетевой адрес остаётся адресом хоста из соединения управления.
- DPAPI защищает токены на уровне профиля Windows. Перед заменой файла приложение проверяет чтение сохранённых данных, шифрует открытые поля и синхронизирует временный файл. Сбой чтения не приводит к сбросу токенов. Переменная окружения влияет только на работающий процесс.
- Для MFT данные NV12 копируются из промежуточной текстуры непосредственно во входной буфер Media Foundation. Буфер входа повторно используется только при флаге `MFT_INPUT_STREAM_DOES_NOT_ADDREF`. Вектор сжатого потока возвращается рабочему потоку для следующего кадра.
- Статистика в HUD показывает потери до повторной передачи и число восстановленных фрагментов отдельно. Пустое окно наблюдения отображается без процента потерь.

## Профили, адаптация и диагностика сеанса

- Общие параметры видео и звука сохранены в прежних полях JSON. Отдельные профили хранятся в `profiles` по нормализованному адресу с портом. Проверка скорости обновляет выбранный профиль. Встроенный хост берёт начальные значения из общих настроек.
- При включённой подстройке клиент оценивает секундные интервалы минимум по 20 пакетам. Три интервала с потерями от 3% или джиттером от 30 мс снижают разрешение на ступень. Для повышения нужны 12 интервалов с потерями до 0,3% и джиттером до 8 мс. После смены цели пять интервалов отводится на стабилизацию.
- Клиент повторяет желаемый предел раз в секунду в `StreamProbe`. Хост проверяет сеанс и порядок запросов, ограничивает частоту изменений и сохраняет исходный предел. Перед подтверждением проверяет кодировщик пробным кадром и возвращает прежний предел при ошибке. Размер в `StreamReport` определяет, когда клиенту нужно обновить декодер и запросить IDR.
- Время захвата считается по локальным часам хоста до передачи кадра кодеру. Для [WGC](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.direct3d11captureframe.systemrelativetime?view=winrt-28000) используется SystemRelativeTime, для [DXGI](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/ns-dxgi1_2-dxgi_outdupl_frame_info) используется LastPresentTime. Для повторной отправки старого кадра без нового захвата время захвата может отсутствовать.
- Микрофон сохраняет счётчик пакетов в течение сеанса и очищает неполный пакет при повторном включении. После потери работающего аудиовыхода хост очищает очередь и повторяет открытие с интервалом от 250 мс до 3 с. Воспроизведение учитывает остаток звука в WASAPI, повышает стартовый запас после кратких провалов и уменьшает его на 10 мс каждые 10 с устойчивой работы. Излишек очереди уходит за счёт ускорения на 0,5%.
