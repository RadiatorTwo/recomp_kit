# CLAUDE.md — recomp_kit

Hand-over for future sessions. What is done and what is open: **PLAN.md** (keep it current).

## Goal (the user's)

One framework for native Rust ports of late-1990s Windows games (32-bit x86 EXE, DirectX /
Glide): the player's EXE recompiled with Cranelift, Windows and DirectX in Rust. Extracted
on 2026-11-07 from future_rust_cop (the most advanced port); the sibling ports (rust_metal,
rustschweine, nuclear_rust_strike, black_white_recomp) each still have their own copy of the
core and stay that way (they do not move onto the kit). New games start from `template/`
with their own copy of the crates.

Only code is shared. **Never commit anything derived from a game's EXE** (code, data, the
EXE's function list belongs in the game's repository, not here). **No game in the kit**: no
game's crate, example or files (`game_files/`), only general code, examples and lessons any
game can use. A game is checked in its own port; the kit by its own tests and the template.

## The user

- New to reverse engineering; explain in plain words, give a recommendation, not a survey.
- Speaks German (answer in German); short sessions, watches usage limits.
- recomp_kit is for other people porting their games, not a personal tool: everything in the
  repository (README, docs, code, comments) is in English and written for those readers,
  never with this user in mind.
- Confirm before anything outward-facing or destructive (pushing, deleting).
- Clean Rust first, performance later. Never run cargo fmt (it reformats whole crates).
- No Co-Authored-By or other AI attribution in commits.
- The goal is **better than the original**, not identical to it like an emulator (the user
  never liked that about emulators). So:
  - the game's own functions have no standing when they produce faults (wrong sorting,
    glitches, crashes): they may be replaced by new Rust code (a hook) instead of being
    worked around in ever more complex ways;
  - game code may be changed or replaced when it brings an advantage (speed) and the result
    is identical (checked by a switch running both, GUIDE 8a);
  - limits of the technology of the time may be lifted (fixed logic rate with pictures
    between, widescreen, resolution, depth buffer, resolution locks, idle loops).
  - visual glitches (sorting, z-fighting, flicker) are fixed whether or not the original has
    them: do not spend time proving it does, never offer it as a reason to leave one. Two
    things reported are two issues unless the user says otherwise.
- Speed before modern effects (GUIDE 8a, then 11). Rules for speed work:
  1. **Our machine is not the reference.** The reference is a machine with 25 % of ours. These
     games are ancient: a reasonably modern machine must run them at 250+ fps without drops.
     So on ours: about 1000 fps, and the worst frame times count, not the average.
  2. **Faster code with the same result replaces the old code.** If game code (or ours) can be
     swapped for something really faster that gives the same result, it is swapped (measured
     A/B, identical by a check switch, GUIDE 8a point 4). Not "may", "is".
  3. **CPU features the game asks for are used, never a fallback to x87.** Old games ask CPUID
     for MMX, SSE and so on because those paths are faster. Reporting "no MMX/SSE" so the game
     takes its x87 or plain integer path is wrong: lift the instructions and report the
     feature. Where the lifter cannot yet, that is a gap to close (PLAN.md), not a choice.
     Before any speed work on a game: `rtools simd` on its EXE and DLLs.
- **No environment variables, ever** (also not for Claude's own scripted tests). They stay set
  until deleted by hand and every shell writes them differently. Temporary things (file
  paths, screenshots, scripted input, debug and comparison switches) are command-line
  arguments of the EXE. Permanent settings that do not come from the game belong in the
  port's own menu (registry). Cheat keys: Cargo feature `cheats`, never in a release. Never add an
  environment variable: `config::env("NAME")` reads the command-line option `--name`. GUIDE
  section 0.
- **Do not be lazy. Finish what was reported.** Done means every part of the report is fixed
  and checked (screenshot or test), not the first cause found. Example: "the vehicle is
  blurry and flickers in motion" is not done when the wheels are fixed and the body is
  ignored. What turns up along the way and belongs to the problem is investigated now, not
  mentioned in passing. If something stays open, say so plainly with the reason. Never call a
  partial fix done.
- Replay the user's recordings with exactly their settings (no window size or renderer
  overrides; only screenshots, input, savestate).
- Never suggest DXGI swap chains or NVIDIA's "layered on DXGI" present method (LESSONS Speed).
- With these old games the GPU is never the limit: a low frame rate is always CPU side
  (game code, our code, draw calls, driver). Never blame the GPU (GUIDE 8a, LESSONS Speed).

## Layout

- `crates/gilrs-core`: a patched copy of the published gilrs-core 0.6.8 (Apache-2.0/MIT),
  used through `[patch.crates-io]` (kit and template): Windows Gaming Input hotplug order,
  disconnect releases everything, Steam Input's pad without stuck buttons and with vibration.
  `PATCH-NOTES.md` lists the changes; `gilrs_core::set_trace` follows pad logging. Excluded
  from the workspace; `tools/new-game.ps1` copies it.

- `crates/recomp`: the core, no game and no Windows in it.
  - `image.rs` PE images (sections with an `exec` flag: `Image::is_code`; imports, exports,
    resources, `rebase`, `combine` for DLLs, `patch` (code bytes changed before compiling,
    old bytes checked: `Game::code_patches`), `relocated` (the words .reloc names: the only
    pointers discovery takes when there are any), `mark_code` (assembly in a data section:
    `Game::code_in_data`, `rtools --code`)), `load_functions(json)`, `set_symbols(txt)`.
  - `discover.rs` the code: functions from a list (`Program::build`) plus extra entries;
    `find_functions(code, seeds)` without a list; jump tables end decoding (`table_bytes`).
  - `lift.rs`, `lift/x87.rs` x86 -> Cranelift IR; `unsupported()` checks an instruction.
    `lift/mmx.rs`: all of MMX plus SSE's integer instructions on MMX registers, as host SSE
    (an MMX register is the low half of a vector); `tests/mmx.rs` checks every one against
    the host CPU. CPUID reports MMX by default (`--no-mmx` for an A/B measurement).
    x87 registers are cached in Cranelift values along straight runs (`x87::Cache`, written
    back at `Lifter::joins` and before non-plain instructions; `X87_CACHE` off for tests);
    24-bit rounding inline (`round24_between`, `round24`); straight runs under 0xc7f lifted
    twice with the SSE rounding set to truncate (`rz_runs`, `versions`, `arith_rz`,
    `rt_mxcsr_rz`); `tests/x87_bench.rs` times it (ignored).
  - `smc.rs` self-modifying code; what a game has beyond `mov [code], x` comes as `SmcSpec`.
  - `jit.rs` compiles everything (cache file `RCMPJIT1`), hooks as `(address, fn)`;
    `--dump=<hex>` disassembles one function's code. `rt_lookup` reads a dense table.
  - `rt.rs` `Cpu`, guest memory (reserved at `FIXED_BASE` if free: the lifter then takes the
    base as a constant, `lift::FIXED_BASE`, in the cache key; `MEM_WRITE_WATCH`,
    `Memory::written`), helpers, call counters (`counter`, `counts`); `rt_hook` gets the
    hook's index from its stub.
  - `ver.rs` versions of an EXE: `Us(0x...)` is an address of the game's reference version,
    `.at()` its place in the version that runs (`select` after `of_exe(versions, data)`).
  - `config.rs` the switches (`env("COUNT")` reads the command-line option `--count=...`,
    `positional()` the EXE's path), the CPUID MMX bit (default off).
- `crates/win32`: the Windows layer (from future_rust_cop's `platform/`, without its
  game modules): `game.rs` (`Identity`, the `Game` trait and its extension traits
  `DialogExt`, `GlideExt`; `game()` / `id()` give the running game), `run.rs` (the program's
  start: setup, compile with cache, run), `setup.rs` (game files, CDs and CD images), `cdrom.rs` (a CD in a drive: TOC, raw
  audio), `splash.rs`,
  `iso.rs`, `mpeg/`, `platform/` (kernel32, user32, gdi32, advapi32, ddraw (with DirectDraw 4), d3d
  (Direct3D 6 by GL: TL vertices, two stages and environment bump mapping, widescreen by
  `d3d::wide_view`), dsound, miles (Miles Sound System on the mixer's voices), dinput
  (gamepads, and the system keyboard and mouse with GetDeviceData; on Windows DualSense pads
  over HID, `dualsense.rs`; a pad per player (`assigned`, chosen in `options::player_pad`),
  one pad at a time works the menus (`menu_pad`, with stick hysteresis), vibration
  `dinput::rumble(player, weak, strong)` through gilrs or the DualSense's output report; the
  game's own force feedback `force_feedback.rs`; wheels and devices' controls learned by moving
  them `wheel.rs`, a wheel's centring and shakes `wheel_force.rs`),
  dshow, dplay, misc,
  window, gl, glide (the version before Future Cop's effects; global state, drawn from any
  thread with its own shared context and `Local` objects, `glFlush` only while two threads
  draw; the alpha test as vertex data), display,
  dialog, vblank (the refreshes of the window's display, numbered: `frame_limit::pace` keeps to
  them), gl (`set_vsync`: swap interval 1, the pace stays the game's; `share`/`Shared`
  and `stage`: Glide pictures are shown by a present thread, `window::present_later`,
  `--present=0` off), sample (sampling profiler, `--sample`), stats (frames a second and a frame time graph in the window, `--stats`; every 10 s a "perf:" line in the log), sysinfo (the "system:" lines for players' reports: system, driver, settings, overlays hooked in), picture_log (`--picture-log=file`, a line per picture), menupad (gamepad in menus; the game gives its items with `Game::menu`), record,
  savestate (the game calls `level_start` / `frame`), cheats (`Game::cheats`, run by the game's
  hook with `run_pending`), setting (registry + switch), hd (replacement textures), tween
  (pictures between logic frames: `LogicClock`, `Pacer` (sleep and spin), `Hist`,
  interpolation with quaternions, `Statics` put back by the pages written, `call_regs`; with
  `hold_turn` / `without_turn` in `platform/mod.rs`)). Guest threads (`platform/mod.rs`):
  one turn, given by priority (SetThreadPriority), Suspend/ResumeThread at loop heads,
  `POLL` cleared while the slice lasts; Sleep(0) sleeps when others run or below normal
  priority. Glide skips texture rows downloaded again unchanged.
- `crates/launcher`: the launcher (egui, `launcher::run`): install from a CD or a CD image
  (`setup::install_image`), the pages of `Game::options` outside the game
  (`Row::saved_choices` / `choose_saved`, `run_only` and binding rows left out), backups of
  the saves (`backups/` next to it), Play; `launcher.cfg`. Its look is the game's
  (`launcher::Look`, plain egui by default; template `launcher/src/look.rs`). GUIDE 8g. Not
  in the template's workspace (its launcher is a workspace of its own); explicit version.
- `crates/tools`: `rtools` (imports, missing, simd (MMX/SSE/3DNow! instructions by feature, and
  the CPUID calls: which faster paths a game or DLL has), dis, at, smc, dialogs, iso, movie, vermap,
  vermatch).
- From Granny (2026-12-25): `isz.rs` (InstallShield 3 archives, `Identity::z_archive`),
  `Identity::editions` (`Edition`: a language's release with CDs of its own, one installed at
  a time, `setup::{edition, change_edition}`) with `setup::{find_discs, saved_discs,
  saved_images}` and the launcher's list of CDs, `platform/vfs.rs` (`Game::mounts`: guest folders and files that are the game
  folder or a file inside a CD image, `iso::IsoFile`; kernel32's files and mmio go through
  it), `platform/cxx_eh.rs` with `rt::rt_catch` (C++ exceptions thrown and caught by the
  game; the lifter's `call_to` and `tests/catch.rs`), the 8-bit screen by GDI palettes
  (`gdi32::system_palette`, `ddraw::screen_palette`), `platform/cursor.rs` (the game's own
  mouse pointers), `GetWindowPlacement`.
- `template/` + `tools/new-game.ps1`: a new game project. The script **copies** crates/recomp,
  win32 and tools into it (no dependency on this repo; the kit's commit goes into its PLAN.md).
- `docs/GUIDE.md` the way through a port, `docs/LESSONS.md` the traps.

## Checks

- `cargo test --release --workspace` (snippet tests of the lifter, x87, SMC, discovery,
  images, and of the Windows layer: guest memory and COM calls as a game makes them).
- `cargo check --release` in `crates/launcher` (not in the workspace).
- A change that a game should show (a lifter fix, input, drawing): checked in a port that has
  the game (its own copy of the crates), never with a game in the kit.
