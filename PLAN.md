# PLAN — recomp_kit

## Done (2026-11-07)

- Core (`recomp`) and Windows layer (`win32`) extracted from future_rust_cop, game-independent:
  `Identity` + `Game` trait; fcop_plain reaches Future Cop's main menu and first mission.
- Fixes from the sibling ports: xlat, segment register moves, pushf/popf, bsf/bsr, AC/ID,
  fnstenv/fldenv/fnsave/frstor, CPUID register order (was wrong in every copy), jump tables
  end decoding, `find_functions`, DLL exports/rebase/combine.
- `rtools`, template, `new-game.ps1`, GUIDE.md, LESSONS.md.
- GitHub repository github.com/RadiatorTwo/recomp_kit, branch `main` (the template's git
  dependency points there).

- New games get a copy of crates/recomp, win32 and tools (`new-game.ps1`), no dependency on
  this repo. The existing ports keep their own cores; they do not move onto the kit.
- Speed from nuclear_rust_strike (its mission ~330 -> ~520 fps): x87 24-bit rounding inline,
  x87 registers cached along straight runs, dense `rt_lookup`, turn slice and quick Glide
  imports, `on_main` per thread, uniform lookups cached (window blit), sampling profiler
  (`SAMPLE`), `DUMP`. fcop_plain checked: menu and first mission.

- Speed from nuclear_rust_strike (2026-11-08, its mission +18% and +10% fps in A/B runs): 24-bit rounding's usual cases cover exact results and zeros, cut in a vector
  register, mode made once a run (`Cpu::x87_mode`); straight runs under 0xc7f lifted twice
  with the SSE rounding set to truncate; `rt_fpu_round` corrected for float stores beyond a
  float's range; `tests/x87_bench.rs`; sampler by offset with `DUMP`. LESSONS: the Glide
  alpha test as vertex data (the kit's Glide has none yet).

- Pictures between logic frames from nuclear_rust_strike: `platform::tween` (`LogicClock`,
  `Hist`, `mix_rotation`, `Statics`, `call_regs`), `hold_turn` / `without_turn`; GUIDE.md 8b,
  LESSONS. The game-specific part (which functions draw, what to interpolate) stays in ports.

- From nuclear_rust_strike (2026-11-09): code patches before compiling (`Image::patch`,
  `Game::code_patches`, test), `gl::set_vsync`; GUIDE 8c point 7, 8d, 8e; LESSONS (screens of
  their own stay 4:3, drawing once, game checks, vsync).

- Speed from nuclear_rust_strike (2026-11-13; it went ~175 -> ~790 fps without effects):
  guest memory at a fixed base (a constant in the code), hook index in the stub, thunks per
  thread, the turn by priority with Suspend/ResumeThread and POLL cleared while the slice
  lasts, Sleep(0) that sleeps, Glide's unchanged texture rows skipped, `tween::Statics` with
  one buffer and the write watch, `tween::Pacer` (sleep and spin; pictures only when shown
  before the next logic frame). GUIDE: goal "better than the original" and its rules
  (section 0), 8a speed before effects (measure, per-call costs, hot game functions in Rust
  checked identical), 11 modern effects. Not yet run on a game (fcop_plain).
- Present thread (2026-11-13): Glide pictures copied on the GPU into one of two textures at
  grBufferSwap and shown by a thread of ours with a shared context (`window::present_later`,
  `gl::Shared`, fences both ways; `--present=0` off). The window's own drawing waits
  for it (`present_wait`, `PAINT`). Not yet run on a game.
- From nuclear_rust_strike (2026-11-13): Glide from any thread (global state, a shared
  context per thread made ahead by the window's thread, vertex arrays and framebuffers per
  thread, glFlush only while two threads draw, pictures of other threads to the present
  thread), Glide's alpha test as vertex data, DirectInput keyboard and mouse (GetDeviceState,
  buffered GetDeviceData, raw mouse motion), VirtualAlloc 64 KB aligned, Watcom's jump tables
  `jmp cs:[reg + table]`, `Game::div_by_zero_goes_on` (divided by 1, logged once), the
  sampler's 40-frame unwind. Checked with fcop_plain.
- From nuclear_rust_strike (2026-11-13): Glide downloads staged on the CPU and uploaded
  together when the texture is next drawn with (`Texture::staged`, `pending`, `commit`; no
  flush per download). With HD replacements on, uploaded at once (they read the original's
  layer). Not yet run on a game.
- From future_rust_cop (2026-11-13): `--stats` (frames a second and a frame time graph
  in the window, `stats.rs`); the sampler counts hooked functions by their lifted originals;
  LESSONS: fps varies ~10% between runs (time the code), the present thread is not a gain in
  every game, a game's display list walker in Rust. Checked with fcop_plain.
- LESSONS from future_rust_cop (2026-11-14): the fixed base's gain without large functions,
  integer-only game functions ported exactly (terrain pass), check `rt_fpu_round` in the profile
  before the x87 work, framebuffer switches' driver cost (bloom).
- LESSONS / GUIDE from future_rust_cop (2026-11-21): batch uploads with glBufferSubData, no set
  lookups in sort comparisons, frame pacing (late frames keep their length, pictures keep their
  schedule, frame logs with the shown game time), vsync near the refresh, gamepad trigger rest,
  savestates and new threads' stacks, depth buffer, shadow map and its ring, tone mapping
  targets; the rules for a port (glitches fixed regardless of the original, no environment
  variables for hand tests, replays with the recording's settings).
- From rustcoil (Recoil, 2026-11-21): game DLLs loaded and compiled with the EXE
  (`Game::dlls`, `platform/module.rs`: MFC 4.2, MSVCRT), the MFC window layer in user32 (WH_CBT
  hook in CreateWindowExA, classes, properties, menus from MENU resources: `platform/menu.rs`),
  gdi32 DC state, DIB sections, GetObjectA of them, TrueType text (`platform/text.rs`,
  ab_glyph), DrawTextA; Glide for real 3D games (perspective-correct textures, depth buffer,
  culling, fog, color mask, Get/SetState, polygon lists, the linear frame buffer); mouse
  positions in Glide's screen pixels (`window::set_screen`); AVI stubs (open fails, the game
  goes on); InstallShield 5/6 cabs (`iscab.rs`, `rtools iscab`), `rtools iso --extract`.
- From rustcoil (2026-11-22): Glide texture arrays grow (64 .. 2048 layers), mipmaps made per
  texture on the CPU, s/t scaled by the texture's size / 256, tmu oow 0 falls back to the
  vertex's for the texture rectangle too, repeated textures wrapped inside the texture with
  mipmaps; DirectInput reads fetch the window's input; a scripted run does not catch the mouse.
  Then: the texture layer in 12 bits (black textures past 256 layers), clamp at the texture's
  edge, a scripted run ignores real mouse and key input over the window. Open: with SHOT and the
  present thread pictures sometimes stop while the game goes on (PRESENT=0 meanwhile).
  And: setup never removes anything (its cleanup put a game's files and CD image into the
  recycle bin), DeleteFileA only inside the game folder, no writes outside it; a hidden cursor
  the game draws itself is not caught (`window::cursor_drawn`); ShowOwnedPopups, WinHelpA.

- From future_rust_cop (2026-11-25): gamepad triggers pressed at 30% beyond each pad's rest
  (`dinput::trigger_down`); a new thread's TIB and stack made in CreateThread / timeSetEvent
  (`thread_stack`, `thread_cpu`); 2D frames with vsync end with glFinish (menu highlight lag);
  the Linux start window reads no settings (`Gl::settings`, it has no game folder) and its error
  has an Open Folder button. LESSONS: a busy menu loop, teleports undone by putting places back,
  blob shadows without the depth test, effect lists cleared every picture, macOS facts. Built on
  Windows; the Linux start window not yet run.

- From motorhead_rust (2026-11-25): Watcom images (virtual sizes 0, .bss without raw data;
  test `watcom_sections`), discovery for Watcom (cs:/es:/ds: prefixes, DGROUP at 2-byte
  steps and its code pointers as entries) and a usual first instruction for candidates found
  as numbers; les/lds (offset only) and aam (test `farptr`); DirectDraw: surface
  QueryInterface adds a reference, 8-bit modes enumerated, GetDC of a surface is the surface,
  ReleaseDC shows the primary; GDI palettes and StretchDIBits into surfaces (Smacker); the
  mixer (CD volume, from rustschweine); winsock without sockets, VERSION, DirectPlay 1
  unavailable, waveOut without a device; kernel32 ReleaseMutex, CopyFileA/MoveFileA (game
  folder only), GetTempFileNameA, CreateProcessA/LoadModule (not started), console,
  GetProfileIntA; user32 keyboard (GetKeyNameTextA, MapVirtualKeyA, ToAscii,
  Get/SetKeyboardState), clipboard (none); RegOpenKeyA. `new-game.ps1` copies crates/indeo.
  LESSONS: Watcom, code in data files, COM references, Smacker. Recoil's `rtools missing`:
  5055 -> 5065 functions, unsupported unchanged; fcop_plain not run (no FCop EXE unpacked).

- From rustcoil (2026-11-26): bloom (`bloom.rs`, after nuclear_rust_strike's; levels
  Off/Low/Medium/High, setting `BloomLevel`, `options::bloom`; `glide::bloom(rows)` once the
  views are drawn) with glide's glow mask (a second attachment: blended primitives without
  depth writes glow, the rest not). GUIDE 11.
- From rustcoil (2026-11-26): x87 speed in the lifter: TOP from one read per cached run
  (`Cache::base`), the status word a variable (`Lifter::fsw`), the rounding's rare ways cold;
  `x87_cache` with fcom and fnstsw, two NaNs equal. Recoil ~10 % (GUIDE 8a).
- From rustcoil (2026-11-26): rep movs / rep stos forward as a loop in the lifted code
  (`Lifter::rep_move`) instead of a call to `rt_string` (Recoil: ~22 million short memcpy /
  memset calls in two minutes, 5 % of the frame); test `string.rs`.
- From rustcoil (2026-11-26): x87 control word and its rounding tests in variables
  (`set_fcw`, `Cpu::x87_mode` gone; Recoil ~1.5 %); `x87_cache` with joins (other values or
  stack depth per edge); test `alias.rs`. Tried without gain: alias regions, x87 registers
  across jumps (LESSONS).
- From motorhead_rust (2026-11-28): x87 under 24 bits to nearest (0x07f, Motorhead's
  renderer): an operation on floats' values is the double rounded to a float when that is a
  float's normal number (`floats`; else the general way, ~60 instructions); straight runs get
  a version for 0x07f (`Lifter::near24`, `NO_NEAR24`) beside 0xc7f's and the usual one; a
  store of a float's value is not rounded (`is_float`), a float loaded and stored again is
  stored as it is (`promoted`). `rt_fpu_round`: a tie beyond a float's range goes by the
  24-bit number's own last bit (`even24`). Overlapping instructions (Watcom's `test ax, imm`
  hiding a `mov`) are joins: a cached x87 value crossed into code also reached from the
  other one (Cranelift's verifier refused the function). The game logs functions Cranelift
  refused (`run.rs`; they stop with "not supported yet" when called). Tests
  `x87_floats_to_nearest`, `x87_store_floats`, `x87_loops`, `x87_cache` (a branch over
  arithmetic, 1000 programs, NaNs compared as NaNs in floats too). Motorhead: 0x456d4c (the
  renderer's polygons) 21.8% -> 20.3% of a race before it went to Rust.

- Gamepads from future_rust_cop (2026-12-05, its work up to 0.17.0): the patched gilrs-core
  (`crates/gilrs-core`, Windows Gaming Input hotplug and Steam Input fixes), a pad per player
  (`options::player_pad`), Swap Pads, Steam Input Fix, one pad at a time in menus with stick
  hysteresis and faster repeat (300/120 ms), Start from the menus' pad, A without a chosen
  item takes the one under the mouse; vibration `dinput::rumble` (gilrs, DualSense output
  report USB and Bluetooth), `options::vibration`; button pictures in binding rows
  (`options::pad_names`, `Game::pad_glyphs`, `options::button_pictures`). Left in
  future_rust_cop: where its game vibrates (`rumble.rs`), its profiles and bindings; its
  test switches for the motors (`FCOP_RUMBLE_TEST`, `_SWAP`) are still environment variables there.

- Launcher from future_rust_cop (2026-12-05, its egui launcher of 0.17.0), without its look:
  `crates/launcher` with `Look` (each game draws its own; template `launcher/src/look.rs`),
  install from a CD image, the settings pages of `Game::options` (`Row::run_only`), backups,
  Play. Left in future_rust_cop: its look (`theme.rs`, Orbitron), its own settings (menu
  music, PlayStation music, texture and sound tools: a game's extra tabs), the compile before
  Play (`--prepare`: the kit's game shows compiling in its start window). Template: the game
  crate is a library (`src/lib.rs`) for the launcher. new-game.ps1 copied the kit's
  `[patch.crates-io]` a second time into a new project (fixed).
- Launcher: settings before the first start (2026-12-05, from rustcoil's launcher): not set
  up yet, the game folder is named for the registry all the same (`game_files/<folder>`,
  made at the first change); the install fills that folder, the settings stay.
- CD music as Ogg Vorbis (2026-12-05, from rustcoil): the audio tracks of a .cue/.bin are
  taken once into `game_files/Music` (`win32::music`, vorbis_rs, quality 0.4: Recoil's 290 MB
  in ~5 s to 26 MB); `cdaudio` plays only these, no longer the .bin files, so the image may
  be anywhere or gone. At the launcher's install (`setup::install_image`, now also from a
  .cue: its data track) and at every start while missing (`setup::music`).
- From rust_drive_4 (Test Drive 4, 2026-12-06): switches are command-line options of the EXE
  (`config::env("TRACE_API")` reads `--trace-api`, `--name=value` or `--name` alone for 1;
  `config::positional()` the EXE's path); no environment variable is read, the prefix
  (`Identity::env_prefix`) is gone. rtools vermap: `--show`. VirtualQuery on the calling
  thread's stack gives the stack's low end as allocation base (Watcom's stack check:
  "Stack Overflow!"). DirectDraw: a surface made without a pixel format takes the display
  mode's bits. CoCreateInstance(CLSID_DirectSound). Glide: NCC tables (grTexDownloadTable
  types 0/1, grTexNCCTable) for YIQ_422 / AYIQ_8422 textures, grSstVRetraceOn on a 60 Hz
  clock, grErrorSetCallback. winmm: mmio (read and write, `mmio.rs`), acmMetrics,
  joyGetNumDevs. kernel32: DosDateTimeToFileTime, FileTimeToDosDateTime, WriteProfileStringA.
- From rust_drive_4 (2026-12-06): `Smc::find` takes x87 stores into code (fst, fstp, fist,
  fistp), not only mov (Test Drive 4's near plane in a compare's immediate; test
  `x87_store_into_code`). LESSONS Discovery.
- From ultimate_race_rust (Ultim@te Race Pro, 2026-12-07): the 16-bit `pusha`/`popa` in the
  lifter (test `pusha16` in `tests/misc.rs`). Imports: RegCreateKeyA, RegDeleteKeyA,
  GetProfileStringA, GetPriorityClass, ReadProcessMemory, SearchPathA, CreateFileMappingA /
  MapViewOfFile / UnmapViewOfFile (from black_white_recomp), WinExec, CharToOemA,
  CreateAcceleratorTableA, DestroyAcceleratorTable, EnumWindows, LoadCursorFromFileA,
  SetClassLongA, CreateDialogParamA (no modeless dialogs: 0), GetUpdateRgn (always
  NULLREGION), InvalidateRgn, ValidateRgn, CreateRectRgn, GetRegionData, joyConfigChanged.
  LoadLibraryA of a missing DLL sets error 1157 (Windows 9x) instead of 126. DirectDraw keeps
  24- and 32-bit surfaces asked for with a pixel format (masks 0xff0000/0xff00/0xff), Blt
  and colour fills convert between 16, 24 and 32 bits. Glide: grDrawPolygon,
  grDrawPlanarPolygon, grAADrawPolygon, guFogGenerateExp, grHints / grTexDetailControl /
  grTexLodBiasValue (ignored), snapped screen coordinates (`unsnap`). LESSONS Windows.
- From the ports (2026-12-20). Checked: tests; Future Cop's first mission with the settings
  menu (pages, values saved); the pacer alone, 144 on 240 and 480 Hz (was 120). Not yet: a
  real gamepad, the menu's flicker by eye, a game that reaches 144.
  - rustemonium: Max FPS kept exactly (`frame_limit::period_on`, `tween::Turns`). rust_ignition
    solved the late pictures another way in its `tween.rs` (not taken).
  - rust_pod_gold: the settings menu without flicker (two overlay textures, drawn only when
    something changed).
  - rust_pod_gold, motorhead_rust: gilrs' own dead zone off, `Pad::stick` raw, one dead zone as
    a setting (`PadDeadZone`, `options::pad_dead_zone`). A port taking this over: its own
    `joystick_axes` and bindings need `out_of_dead_zone`; pad recordings made before have the
    old dead zone in them already.
  - ultimate_race_rust: registry.txt written into registry.txt.new and renamed; RegDeleteKeyA
    saves.

- From the ports (2026-12-20), speed and its measuring:
  - Template: `lto = "thin"` in the release profile (rust_pod_gold, ultimate_race_rust: +5..9 %
    in POD's races); what is shipped is built with `--profile dist` (fat LTO, one codegen unit)
    instead of the ports' CI environment variables.
  - The log for players' reports (expendable_rust `sysinfo.rs` and its "perf:" lines, with
    motorhead_rust's hooked libraries, refresh rates and the picture's time split by pace,
    handing over and the game): `Identity::version`, `Game::place`; the launcher's "Detailed
    performance log" (`--sample`; on Linux the game's output into the log beside it).
  - `--picture-log` (motorhead_rust `picture_log.rs`; here it logs without the game's counters
    too).
  - Glide's read-back on the GPU straight into guest memory, the depth buffer converted a row
    at a time, a picture late only by `GlideExt::late_depth`, `glide::depth_at` (motorhead_rust
    250515c).
  - Checked: tests (the perf line, the settings line, this computer's system lines); Future Cop
    (a scratch project outside the kit on these crates): every "system:" and "perf:" line, a
    picture log of 1100 pictures, its first mission. Not checked in a game: the read-back
    (Future Cop reads no frame buffer; Motorhead without its port's hooks cannot reach a race).
    Check it when a game that locks the frame buffer for reading takes the kit's crates.

## Open code fixes (known from future_rust_cop, not yet in the kit)

- `glide.rs`: check how batches are uploaded (glBufferSubData, no map per batch; the kit
  orphans the buffer with glBufferData now).
- macOS (Apple Silicon): game on the main thread, stack size from `build.rs`, 16 KB pages,
  the guest base read at run time, the app bundle's folder (future_rust_cop 2026-11-24).

## Next

### Backports between the ports and the kit (state 2026-12-20, go on here)

Found by comparing each port's `crates/` with the kit's history. Done: the four of 2026-12-20
(above, b69077f..6b9c38e).

- [ ] By hand: the settings menu over a running game (no flicker), a real gamepad (dead zone
  0 and 10%, the D-pad, plugging in and out).
- [x] From rustemonium 8cd7ee0 (2026-12-20): single `movs`/`stos` without rep inline (`lift.rs`
  `move_one`, `tests/string.rs`), texture lookups by a plain hash and once a primitive
  (`glide.rs` `AddrHasher`), `rt_lookup` without a search for imports (`Dispatch::far`), the
  write watch without a reset (`rt.rs` `written_so_far`, `watch_again`, `tests/write_watch.rs`),
  used by `tween::Statics`. Checked with fcop_plain (menu, first mission). The gain is not
  measured in the kit: fcop_plain runs at its own 37 fps and does not use `Statics`.
- [x] From rust_ignition 19890ee (2026-12-20): displays with variable refresh noticed
  (`gl::refresh_free`, in the kit only in fullscreen) and paced by the clock alone
  (`frame_limit::period`). Its `Pacer` was not taken: `tween::Turns` keeps the average rate and
  smooths the refreshes. Only unit tests so far.
- [x] From motorhead_rust a43d25e (2026-12-20): a logic frame each refresh on a display of the
  logic's rate (`frame_limit::locked`, `pace_locked`, `LogicClock::step`, `gl::set_swap_wait`).
  Only unit tests so far, also not checked on a real 60 Hz display in the port.
- [x] From rust_pod_gold (2026-12-21, its issue #22): the pace on the display's own refreshes
  (`vblank.rs`, `tween::Turns` by refresh numbers, `frame_limit::pace`), one picture kept ready
  from 100 Hz on (`gl::set_queue`); LESSONS Vsync rewritten. In place of `gl::swap_grid`,
  `gl::refresh_free`, `gl::set_swap_wait`, `window::vblank` and the setting "Display pace"
  (`options::display_pace`: a port that has the row drops it). Measured in POD (480 Hz: 453 ->
  478 fps; 120 on 240 Hz: 101 -> 120); in the kit only unit tests. The clock's turns
  (`clock_turn`) keep the kit's average rate, POD's do not. Ports with a copy of the old pace:
  not changed yet. The launcher: two columns for long pages, buttons under the image field.
- [x] From rustemonium (2026-12-21): `Pacer::next_swap`, when the next picture is best swapped,
  for a port that waits before drawing it. The new pace measured there too (480 Hz: 452 -> ~480
  pictures a second, 99th percentile between two 4.18 -> 2.13 ms).
- [ ] To check in a game that uses `frame_limit`: a G-Sync/FreeSync display in fullscreen; a 60 Hz
  display with the logic locked.
- [x] From motorhead_rust 34e39c1 (2026-12-20): the game's own force feedback
  (`force_feedback.rs`: the pads report it; several effects at once, of each motor the
  strongest; a rest only for endless periodic effects set while playing, so a one-off shake is
  felt in full; stopped by Unacquire, DIES_SOLO, Release, the settings menu, a savestate whose
  effect is gone; GetEffectInfo), wheels (`wheel.rs`: steering learned, `Wheel turn` in the kit
  for every game, devices' controls for a port's bindings, `Pad::device`, `pad@D0`), the wheel's
  forces (`wheel_force.rs`; tried again while the window is not in front, where motorhead_rust
  gave up for good; the wheel no longer shaken by gilrs too), triggers recorded as far as
  pulled. Settings rows `road_rumble`, `wheel_steering`, `wheel_turn`, `wheel_centring`,
  `wheel_effects`. In the F10 menu a waiting row takes every pad button and Start. Not taken:
  `PortEffect` (`rumble_for` does it), stick directions as bindings (rust_pod_gold's, later),
  the launcher's binding rows, the old pedal rows' move. Checked: tests (a game's calls through
  guest memory onto the motors, learning, the menu's waiting rows); fcop_plain's first mission
  (Future Cop makes three effects and plays none: still); the F10 rows with the scripted pad
  (Y and Start bound, `Move it...` waits past RT, B gives up). Not checked: a real wheel and
  real motors (none here), Linux.
- [x] From rustemonium (2026-12-20): setup from the game's CD in a drive (`cdrom.rs`, Windows
  and Linux; `setup::found_disc`, `install_disc`, `from_folder`; `music::from_disc`; the
  launcher's "CD in D:\" and "Drive"). Checked in rustemonium: an empty folder with only the
  .cue/.bin, the data track as an ISO mounted as a drive (files the same, TOC read, main menu),
  `music::tests::disc_as_image`. Not checked: a real CD drive (none here), Linux, the
  launcher's buttons clicked.
- [x] From expendable_rust 432afd9 (2026-12-20): Miles Sound System (`miles.rs`: 2D and 3D
  samples, IMA and MS ADPCM files, double buffering for RAD's movie players, timers; Miles
  5.0h's integer distances; `MSS32.DLL` a system DLL for GetProcAddress) on voices of the mixer
  (`dsound::sample_*`: signed 8 bits, linear gain, loop counts, buffers played one after the
  other; left out of a savestate's fingerprint); DirectDraw 4 (`IDirectDraw4`,
  DDSURFACEDESC2, pixel formats with masks, mipmaps, stamps, GetUniquenessValue,
  EnumAttachedSurfaces; the kit's 8/24/32-bit surfaces and conversions kept); Direct3D 6
  (`d3d.rs`: IDirect3D3, Device3, Viewport3, Material3, Texture2, vertex buffers; TL vertices
  drawn by GL with two stages, environment bump mapping, fog, MSAA and filtering of the
  settings, widescreen while the game says it draws a view, blits onto a Direct3D picture
  drawn by GL; `Game::before_flip`, `options::widescreen`). Not taken (Expendable's own): its
  models on the GPU (`mesh.rs`, `VS_MODEL`, markers) and its environment bump mapping of
  marked faces (`EnvBump`, the setting and its strength). Checked: tests (Miles' samples into
  the mixer, IMA ADPCM, DirectDraw 4 surfaces and Load, Direct3D state through guest memory);
  workspace and launcher build. Not checked in a game: the kit has none, and expendable_rust
  keeps its own copy.
- [ ] Into the kit, later: slider rows and mouse speed (expendable_rust), tabs in several lines
  and stick directions as bindings (rust_pod_gold), relative mouse motion in recordings
  (rustcoil), checkpoints in recordings (rust_ignition), `glide::set_columns` (ultimate_race_rust),
  binding and learning rows in the launcher (motorhead_rust's `page_tab`, `dinput::poll_outside`).
  Large, when a game needs them: `sgl_list.rs` (rust_pod_gold), shadows (motorhead_rust).
- [ ] Kit fixes missing in ports (seen in the code, whether a game is affected is not tested):
  - 5523515 (x87 cache at a fall into the next function): done 2026-12-20 (motorhead_rust
    2041a53 on world-scene, rust_pod_gold 1d3a249, rustcoil f564a75; tests, each game compiled
    whole and started).
  - ec9f6bf (`without_turn` keeps a held turn): rust_pod_gold, rust_ignition, rustcoil.
  - bd2324b (key repeat folded): all but rustemonium and rustemonium2.
  - 9f9aeb5 (limiter after the mix): all but rustemonium, rustemonium2 and ultimate_race_rust.
  - 7b37983 (sound without gaps): expendable_rust, motorhead_rust, rustcoil.
- [ ] Lifter: Cranelift's verifier refuses four of Future Cop's functions (0x45b6db, 0x45b7cc,
  0x45dab0, 0x45dac1: "uses value arg from non-dominating block"; seen with the example
  removed on 2026-12-20, the game in future_rust_cop/game_files). Find the pattern, make a
  snippet test of it in the kit, fix it there.
- Removed 2026-12-20 (the user): `examples/fcop_plain` (Future Cop on the kit) and the kit's
  `game_files/` (moved to future_rust_cop/game_files). The kit holds no game; what the example
  showed in general (functions read at run time, a patch table, `launcher::Plain`) is in the
  template's comments. "Checked with fcop_plain" above is history.

### From Granny (2026-12-25)

Taken over whole (the kit stood at c426817, the commit Granny's copy was made from): see
CLAUDE.md "From Granny". Checked in the port (logos, intro and title show) and by the tests
that came with it. Open there and here:

- a `throw` passes exception handlers that are not C++'s without running them;
- the game's own mouse pointer was not seen yet (no screenshot holds it);
- `Dc::clip` (SelectClipRgn) is kept, nothing drawn into a DC is clipped by it;
- `RealizePalette` puts entry k at colour k: no mixing with the 20 static colours
  (`SetSystemPaletteUse` is only kept).

### Other

0. Move the permanent switches (window size, renderer, present thread, filter, MSAA) into the
   settings menu; they are command-line arguments now (from rust_drive_4, 2026-12-06), not
   environment variables any more.
0. SIMD instead of x87 (GUIDE 8a, rule 3). MMX: done (2026-12-11, `lift/mmx.rs`, every
   instruction checked against the host CPU, reported by default). Open: SSE (float `*ps`/
   `*ss`, mxcsr, fxsave/fxrstor, prefetch, sfence; then CPUID bit 25), 3DNow! if a game has
   it; carry `lift/mmx.rs` into the ports that have MMX code (`rtools simd`: Recoil, and
   Bink/Smacker/Miles in Expendable and Motorhead) and measure A/B with `--no-mmx`.

Grow the kit for future games, one piece at a time, with tests:

1. From the sibling ports, when a game needs it:
   - black_white: ~90 kernel32 imports (INI, file mapping, Find*, CreateProcess, date/time),
     ~37 user32, advapi32 RegEnum*/RegCreate/RegDelete, DLL loading (`Module`, DllMain,
     `run_library`), winsock stub, small DLLs (IMM32, COMCTL32, SHELL32, VERSION), mscab/iscab;
   - rustschweine: gdi32 bitmap DCs, DirectDraw 7, Direct3D 7 (`d3d.rs`), the mixer* CD volume (CD audio from
     .cue is in the kit since Recoil: `cdaudio.rs`, MCI and aux*);
   - rust_metal: Direct3D 9, COM passthrough, ole32 class registry, winmm timers, crash
     reports, sampling profiler, Media Foundation music; speed work in the lifter (flag
     crossings, cmp+jcc fusion, x87 values in variables, inline string ops, Direct dispatch);
   - nuclear_rust_strike: Watcom images, CodeView names, Miles Sound System.
   - future_rust_cop: the Glide effect points (vertex depth, `post_3d`, primitive census) if a
     Glide game wants its effects.
2. From nuclear_rust_strike: its effects (ao, lights, shadows, bloom, heat, zbuffer,
   particles) when a game wants them.
3. Difftest (Unicorn, GPL-2.0) as its own crate `crates/difftest` (still in future_rust_cop).
4. Video formats beyond MPEG-1 (Bink, AVI) when a game needs them (Smacker: the game's own
   SMACKW32.DLL compiled with it). waveOut on our mixer: done (`waveout.rs`, from motorhead_rust).
