# Guide: porting an old Windows game with recomp_kit

For games of the late 90s and early 2000s: a 32-bit Windows EXE (x86), DirectX 3 to 7 or
Glide, DirectSound, DirectInput. The game is not emulated. When the program starts, the
player's EXE is translated into machine code for their own computer (Cranelift), and Rust code
takes the place of Windows and DirectX. Every step has a **Done when ...**. Only then go on.

The new project gets a **copy** of the framework (`crates/recomp`, `crates/win32`,
`crates/tools`). The copy belongs to the game: change it wherever the game needs it. Tools:
`cargo build --release -p tools` in the game project gives `target/release/rtools`.

---

## 0. Ground rules (before anything else)

- Only **code** is shared. Players bring their own copy of the game.
- **Never commit** the EXE, data from it, translated code, textures, sounds or videos.
  `game_files/`, `*.iso` and `*.bin` are in `.gitignore`.
- Allowed: addresses, names and your own descriptions (`data/symbols.txt`), function bounds
  from Ghidra (`data/functions.json`), address maps between versions.

### Goal: better than the original, not the same

The port is not an emulator. It is not meant to run 100 % like the original on its hardware,
but **better**: faster, smoother, without the faults and limits of the technology of the time.
Three rules follow from that:

1. **Faulty game functions have no standing.** If they produce faults (wrong sorting,
   graphics glitches, crashes), they may be replaced by new Rust code instead of working
   around the fault with more and more effort.
2. **Game code may be changed when it brings an advantage and the result is identical.** A
   hot function (projection, polygon setup) runs in Rust if it gives the same result: the
   same operations in the same order, the same rounding, the original's quirks too. Every such
   replacement gets a check switch (`--...-check`: both run, differences are logged)
   and is only taken over when nothing differs over millions of calls (section 8a).
3. **Limits of the technology of the time may be lifted.** Whatever is only owed to the
   hardware of back then is made better, as long as the game stays the same game (its logic,
   its flow, its intended look): a fixed logic rate with pictures in between instead of 30/60
   fps (8b), widescreen (8c), high resolution, MSAA, texture filtering, a depth buffer instead
   of an ordering table that sorts wrong, locks to 640x480 (8d), vsync (8e), stutter from
   whole-number camera angles (8b point 7), idle loops that burn a core (LESSONS, Threads).
   After that come modern effects (section 11), as settings that can be switched off.

### A depth buffer when the game has none

If the game has no depth buffer (it sorts its faces by one depth each, an ordering table, a
painter's algorithm), the port makes one. Sorting by a single value per face is always wrong
somewhere: a tree's foot under the ground in front of it, faces that flicker against each
other. This is not an optional effect but part of the port, done as soon as the picture goes
through the GPU. Glide games: section 11 and LESSONS, Depth buffer. Games with a software
renderer: draw the game's primitive lists on the GPU first (Ignition `gpu/`), then the depth
from the game's projected points (LESSONS, Depth buffer).

### No environment variables

Environment variables stay set until someone deletes them by hand. Starting the EXE again
is not enough, so an old switch keeps changing the game long after it was needed. And every
shell writes them differently (cmd, PowerShell, bash). So a port does not read any:

- **Temporary things** (a file path, a screenshot name, scripted input, a debug switch, a
  comparison check) are **command-line arguments** of the EXE, for example
  `mygame.exe --shot=shot.png --input="5000:click@320,240"` (`--name=value`, or `--name` alone
  for on; `recomp::config::env("SHOT")` reads `--shot`). They are gone with the next start.
- **Permanent settings** that do not come from the game itself (renderer, window size, vsync,
  widescreen, effects, gamepad) belong in **the port's own settings menu** (section 8f), stored
  in the registry.
- Cheat keys for testing: a Cargo feature (`cheats`), never in a release.

This also applies to AI assistants working on a port: never add an environment variable,
never tell anyone to set one. A new switch is an argument or a menu box.

### Finish what was reported

A problem is done when everything that was reported is fixed and checked, not when the first
cause is found. When working on a problem (by hand or with an AI assistant):

- Fix the whole thing that was reported. Example: "the car is blurry and flickers while it
  moves". A fix for the wheels alone is not done, the car's body is still blurry. Check every
  part the report names, in a screenshot or a test, before calling it fixed.
- Whatever turns up along the way that belongs to the problem gets investigated now, not
  mentioned in passing and left behind. Something found that does not belong to it goes into
  PLAN.md as an open point.
- If a part cannot be fixed in this go, say so plainly: what is fixed, what is still open and
  why. Never report a partial fix as done.

## 1. Create the project

```powershell
..\recomp_kit\tools\new-game.ps1 -Name gun_metal -Title "Gun Metal" -Target ..\gun_metal
```

The script copies the framework into `crates/` and notes in `PLAN.md` which recomp_kit commit
it came from. Then, in the new project:

1. Put the game's EXE into `game_files/<folder>/` (the CD's content or an installed folder).
2. Enter the EXE's SHA-256 in `VERSIONS` in `src/main.rs`:
   `certutil -hashfile GAME.EXE SHA256` (lower case, no spaces).
3. Fill in `Identity`: title, EXE name, folder, registry key and the CD label if the game
   checks for its CD. `rtools imports` shows whether `RegOpenKeyExA` is used. The key itself
   is plain text in the EXE (find it with `strings`, for example).

**Done when** `cargo build --release` works and the program finds the EXE ("Compiling the
game..." in the splash).

## 2. Find the functions

The recompiler translates one function at a time. There are two ways:

- **Without Ghidra** (the template's default): `find_functions` follows calls from the entry
  point and looks for code addresses in data. For Future Cop that gives 1737 of 2176. Watcom
  EXEs (sections BEGTEXT/DGROUP) work too (Motorhead: about 2200). With DLLs of the game
  (`Game::dlls`), `platform::module::seeds()` belong to the entry points.
- **With Ghidra** (more exact, recommended once it gets serious): analyse the EXE in Ghidra,
  export the functions as JSON (`[{"addr": "0x401000", "size": 123, "name": "FUN_00401000"}, ...]`)
  to `data/functions.json` and use `load_functions(include_str!(...))` in `functions()`.

An EXE with relocations (a .reloc section, as MSVC builds often have) names every word that
holds an address: then only those words count as pointers, in data and in code. Without
relocations every aligned word is tried.

Some games keep hand-written assembly in a section that is not flagged executable (Ignition:
a decoder in .data, a whole section `code` flagged as writable data). Give those ranges as
`Game::code_in_data` (start, end): the section is split and the range compiled like the rest
(`Image::mark_code`). `rtools` takes the same ranges as `--code <start>:<end>` (repeatable).

To check: `rtools missing game_files\X\GAME.EXE` counts the functions and lists unsupported
instructions. `rtools dis <exe> <address>` shows one function the way discovery sees it.

**Done when** `rtools missing` reports a plausible number of functions.

## 3. Missing instructions

`rtools missing` lists instructions the lifter (`crates/recomp/src/lift.rs`) cannot handle yet.
Each one goes into the copy in the game project, with a test in `crates/recomp/tests/`
(examples: `misc.rs`, `x87.rs`). Such a test builds a small piece of x86 with iced, translates
it and compares it with the expected result. FPU instructions go in `lift/x87.rs`. New
instructions help every game, so also bring them back into recomp_kit.

**Done when** `rtools missing` reports "0 instructions not supported" and
`cargo test --release -p recomp` passes.

## 4. Imports: until the window opens

The game calls Windows functions (imports). At start the program lists the ones still missing
("N imports not implemented yet: ..."). If the game calls one of them, it stops with a message.

- `rtools imports <exe>`: all imports, by DLL.
- Implement all of the EXE's own imports early, not only when the game stops at them. The rare
  ones are called late (Recoil: CompareFileTime only at the end of the first level). Those of
  the DLLs loaded along with it (MFC, MSVCRT) mostly stay unused.
- Generally useful imports go into `crates/win32/src/platform/<dll>.rs` (table `IMPORTS`:
  name, number of stdcall arguments or -1 for cdecl, Rust function). Before writing one, look
  in the sibling ports (see the framework's PLAN.md: black_white has about 90 more kernel32
  functions, rust_metal Direct3D 9, rustschweine Direct3D 7 and CD audio). The Miles Sound
  System (`miles.rs`, `MSS32.DLL`: samples 2D and 3D, the movie players' streams) is here.
- DLLs that only concern this game: `Game::import` in the game project.
- Debugging: `--trace-api` (every import call with its caller),
  `--trace-msg` (window messages), `--watch` (where the game hangs, every
  2 s), `--trace-reg` (registry).

- C++ exceptions (`RaiseException` with the code 0xe06d7363, a game built with Visual C++):
  a `throw` goes to the game's own `catch` (`platform/cxx_eh.rs` reads the compiler's tables,
  `recomp::rt::rt_catch` goes on in the catching function). Some games throw where nothing is
  wrong (a scene's optional part that is not there). A throw nobody catches ends the game: the
  log then shows the thrown object's first words, the text they point to, and the callers.
  That is usually the game's own error message and names what it missed.
- The game wants its files in the installer's folders, or on its CDs: `Game::mounts` shows
  it folders and files that lie elsewhere (`platform/vfs.rs`): a guest folder that is the
  game folder, a guest file that is a file inside the image of CD n (read in place, never
  copied: `iso::IsoFile`). `CreateFileA`, `FindFirstFileA`, `GetFileAttributesA` and `mmioOpenA`
  follow them. Look for a hard-disk mode in the game before answering its CD questions (a
  switch or an .ini entry of the developers': a game on several CDs then never asks for one).

**Done when** the game's window opens.

## 5. Self-modifying code

Old software renderers write into their own code (constants, jump distances). `Smc::find`
finds most of it by itself (`mov [code address], x`). `rtools smc <exe>` shows what was found.
If the game rewrites code from a table (Future Cop: 555/565 pixel formats), enter the table in
`Game::smc` (`PatchTable { at, variants }`) and check it with
`rtools smc <exe> --patch <address>:<n>`.

**Done when** the game no longer crashes at places that change their own code (crash messages
name the function).

## 6. Picture

- 2D menus through DirectDraw (`ddraw.rs`) mostly work right away.
- A game for a screen of 256 colours may set them with GDI and draw with DirectDraw
  (`CreatePalette`, `SelectPalette`, `RealizePalette` on the window's DC, no DirectDraw
  palette at all): the primary surface then shows GDI's system palette. After
  `SetDisplayMode(.., 8)` `GetDeviceCaps` answers as such a screen (SIZEPALETTE 256,
  RC_PALETTE). A black picture with the game running: look at the palette calls in
  `--trace-api`. Mouse pointers the game builds itself (`CreateIconIndirect`, `SetCursor`)
  are the window's pointer (`platform/cursor.rs`).
- 3D: Glide (`glide.rs`, OpenGL) is done. PowerVR SGL (`sgl.rs`: the "SGL Direct" calls
  `sgl_*`/`sgltri_*`; `pvr.rs` draws them on OpenGL by the board's own rules: hidden
  surfaces per pixel, translucent passes, its shading, fog and texels) is there for games that
  load SGL.DLL
  (ultimate_race_rust); both DLLs are offered, the game chooses. Direct3D 6 (`d3d.rs`, from
  IDirectDraw4: transformed and lit vertices drawn by OpenGL, the fixed-function stages with
  environment bump mapping, the settings' MSAA and texture filtering) is here; `--d3d-log 1`
  logs its calls. Widescreen: a hook calls `d3d::wide_view()` while the game draws its 3D
  view, the visibility code reads `d3d::wide()`, the settings page takes
  `options::widescreen()`. A port that paces its pictures waits in `Game::before_flip`.
  Untransformed vertices and lights are not drawn yet. Direct3D 7 and 9 are in the sibling
  ports (rustschweine `d3d.rs`, rust_metal `d3d9/`). Bring them into the framework when a
  game needs them.
- Screenshots: `--shot=shot.png` (every 0.5 s. `{t}` in the name is replaced by the
  milliseconds, `{n}` by a number, so every picture is kept), `--window=1280x960`.
  `--shot-every=ms` sets the interval (0: every picture shown), `--shot-from=ms` the start:
  motion and single wrong pictures, picture by picture.

**Done when** the main menu on the screenshot looks like the original.

## 7. Scripted input (repeatable tests)

- `--input="5000:click@320,240 8000:Enter 9000:Up*2000"`: input at fixed times
  (ms after the game starts). Mouse positions are in 640x480 game pixels, `*n` holds for n ms,
  `text@Name` types, `pad@A*500` is the gamepad and `@file.txt` reads the list from a file.
- `--record=file.txt`: record your own input and play it back later with
  `--input=@file.txt`. F11 sets a mark with a screenshot. In a game with a fixed logic rate
  (8b) the recording counts in logic frames and saves the whole game at a race's or level's
  start (`file.txt.1.state`): the replay goes exactly as recorded
  (`win32::platform::input_clock`: `start` at the first logic frame, `logic_frame` at each).
  A script with times in ms never reaches the same place deep in a race: let the player
  record the way there.
- `--no-video`: videos end at once.
- `--audio-out=file.wav`: what the mixer gives out (DirectSound, CD music, the videos'
  sound), written as a WAV (16-bit stereo at the device's rate). Check the sound without
  listening: loudness per second, samples at full scale. The header is brought up to date
  every second, so a killed run still leaves a whole file.
- `--background`: no start window, the game's window on a monitor other than the
  main one and without taking the focus, so you keep working while tests run.

**Done when** a script leads into the first level the same way every time.

## 8. Hooks: your own Rust functions instead of the game's

For everything beyond "rebuilding Windows" (widescreen, frame rate, cheats, gamepad layout,
faults of the original): replace a game function with Rust.

**Rule** (section 0): original functions have no standing when they produce faults. They may
also be replaced for an advantage (speed) if the result is identical. Faithfulness to the
original does not extend to its faults and limits.

- In `src/hooks.rs`: `(Us(0x406a30), my_function)`. Addresses are those of the reference
  version (the first in `VERSIONS`). `.at()` converts them for other versions.
- `call_original(c, address)` calls the original function. Arguments come from
  `win32::platform::arg(c, k)`.
- Whatever you learn about a function goes into `data/symbols.txt` right away (address, name,
  description, "?" for guesses). Crash messages and `rtools dis` then show names.
- Debug commands: `Game::cheats` (name, Shift+F key, function). A hook on the frame wait
  function calls `cheats::run_pending(c)` and `savestate::frame()`.

## 8a. Speed: before modern effects

Fast first, then pretty. Effects (SSAO, shadows, lights, bloom) each cost 10 to 30 % of the
frame rate, and whatever was slow before does not get faster with them. That way Nuclear
Strike went from about 175 to about 790 fps without effects (mission 1). The goal was 500.

**Rules for speed work:**

1. **Your machine is not the reference.** Aim for a machine with a quarter of a current
   high-end machine's speed. These games are ancient: a reasonably modern machine must run
   them at 250+ fps without drops. On a high-end development machine that means about
   1000 fps, and the worst frame times count, not the average (`--stats` shows the graph).
2. **Faster code with the same result replaces the old code.** When game code, or the kit's
   own code, can be swapped for something that is really faster (measured A/B) and gives the
   same result (checked by a switch running both, point 4), it is swapped.
3. **Use the CPU features the game asks for; never force it back to x87.** Games of the time
   ask CPUID for MMX, SSE (3DNow!) because those paths are faster than their x87 or plain
   integer paths. Hiding a feature so the game takes the slow path is wrong: lift the
   instructions and report the feature. Where the lifter cannot do them yet (see LESSONS,
   CPU), that is a gap to close, not a setting to keep. Start every speed job with
   `rtools simd <exe>` (and on its DLLs: Bink, Smacker, Miles have MMX paths): it lists the
   vector instructions by the feature they need and where the game asks CPUID. MMX is lifted
   and reported by default; `--no-mmx` turns it off for an A/B measurement.

**Rule: with these old games the GPU is never the limit.** Their scenes have a few thousand
triangles, and any GPU of today draws them in a fraction of a millisecond. If the frame rate is
low, the cause is on the CPU side: translated game code, your own Rust code per call, too many
draw calls or state changes, uploads, waiting for the turn, the driver (SwapBuffers, glFlush,
synchronisation). Never explain it with "the GPU can't keep up" and do not start by cutting
shaders or resolution. Measure (point 1) and look on the CPU side.

In this order:

1. **Measure, don't guess.** `--sample` (samples of the game thread every 2 s: game
   function or host module), `--prof` (time in imports and waiting for the turn). To
   resolve your own Rust code, use `--sample-raw=<file>` against a link map
   (`cargo rustc --release --bin <game> -- -C link-arg=/MAP:<file>`, with its own target
   folder) or `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only` and llvm-symbolizer. Measure
   every change as A/B. Runs of the same build vary by about 5 % (LESSONS, Threads:
   hyperthreads).
   The log always has what a player's report needs (`sysinfo.rs`): at the start "system:"
   lines (the port's version from `Identity::version`, the system, processor, memory, the
   settings saved, OpenGL's driver), then the displays' refresh rates and the programs hooked
   into ours (overlays: RivaTuner, Discord, OBS, ReShade), and every 10 s a "perf:" line
   (`stats.rs`: fps, 1 % low, the longest frame, frames over 50 ms, where the game was:
   `Game::place`; for Glide pictures also the time waited for the pace, handing over, and the
   game and drawing). The launcher's "Detailed performance log" starts the game with `--sample`.
   Drops now and then: `--picture-log=<file>`, a line per picture (its time, the pace's wait,
   Glide's draws and vertices; the game adds a kind and counters of its own,
   `picture_log::kind`, `columns`, `count`), as motorhead_rust found its drops follow the
   geometry the game draws.
2. **What the kit already brings** (nothing to do, but know that it is there): guest memory at
   a fixed address (`rt::FIXED_BASE`, the base is a constant in the code: +11 %), x87 in
   registers and 24-bit rounding inline (`lift/x87.rs`), a dense table for indirect calls, the
   hook index in the stub, thunks per thread, the turn with a time slice and priorities (loop
   heads do not call `rt_yield` while the slice lasts), Sleep(0) without spinning, texture rows
   that did not change are not uploaded again, and pictures in between only write back the
   pages they changed (`tween::Statics`, write watch).
   grLfbUnlock only draws the bands of rows the game wrote to (Recoil's HUD: the whole buffer
   cost about 0.6 ms per picture) and the same pixels as the last unlock are drawn again
   without converting and sending them (Pandemonium's main menu copies its whole background
   into the LFB every frame: 1.6 ms a picture before, 0.05 after), the font file is looked up once per font (`Path::exists`
   opens the file on Windows), and `--sample` also logs the pictures per second. For
   measuring, add a switch to the game that turns pacing off (Recoil: `RUSTCOIL_UNPACED=1`)
   and a replay that leads into the mission.
   If the profile by function is flat, measure by guest instruction:
   `--sample=insn` logs the hottest instructions (the lifter remembers the guest
   address for every piece of machine code, `jit::guest_at`). `--dump=<hex>` shows a
   function's machine code with the guest addresses (`--dump-clif` the IR as well).
   With Recoil the time was then almost never in the game code itself but in what the lifter
   made of it. Small functions (up to 24 instructions, not hooked, left only by `ret`) are
   lifted into their callers at each direct call (`Lifter::inline_call`): no state stored and
   loaded around the call, ~100 host instructions saved each time (POD Gold's lighting called
   a 6-instruction function 31 million times a second: 156 -> 238 fps; `--no-inline`
   turns it off). Several `tween::Statics` each keep a buffer of their own (one shared buffer
   never matched their sizes, and every picture copied the whole range there and back).
   x87 under 53 or 64 bits truncating (Ultim@te Race Pro's 0xe3f, all the time) is inline
   too (`chop53`: the nearest double, one step toward zero by the sign of its error; before,
   every operation called `rt_fpu_round`: 45 % of a race). Glide keeps its batch when only
   the blending changes and draws it in parts (`Glide::parts`; ~200 opaque/translucent
   switches a picture had SwapBuffers wait ~1.3 ms for the driver).
   x87 runs now have a version of their own for the usual control words (53/64
   bit, round to nearest, `--no-usual87` turns it off), and flags are only computed
   where they are read (`--flags-all` turns that off). In a cached x87 run TOP is
   read once and every later slot is that plus a constant (no `(top + 1) & 7` chain per fld),
   the status word is a variable (in memory only across calls and exits), and the rounding's
   rare ways are cold blocks at the function's end (Recoil: ~10 %). rep movs / rep stos
   forward are a loop in the code, not a call (a game's memcpy and memset); the x87 control
   word and its rounding tests are variables, made where it changes. Unpaced, `LogicClock::frame`
   allows 64 pictures per logic frame. A bubble sort in the game (Recoil 0x4b13b0) is a case
   for point 4: sort stably in Rust, then carry on in the game code behind it (that address
   as an entry point of its own, with stack and registers as the game has them there).
3. **Cost per call in your own code.** At hundreds of thousands of calls a second everything
   counts: no locks, no `Arc` clones, no hash maps with SipHash, no `Vec` per primitive, no
   environment variable per call (read it once), no system calls (`glGetUniformLocation`, and
   `Instant::now` in hot loops: use `tsc`). Use thread-local copies, tables indexed by address,
   open addressing. The template's release profile has LTO (`lto = "thin"`; what is shipped
   is built with `--profile dist`: fat LTO, one codegen unit, the CI's `build.yml`): without it every
   `mem().rd32()` and `Us::at()` from the game's crate into the kit's crates is a real call
   (POD Gold: half the game thread was host code; thin +7 %, fat +9 %). Measure host code with
   `--sample-raw` against a link map before guessing.
   Glide's `grLfbLock` for reading is done on the GPU: brought down to the screen's size,
   turned the right way up and converted to 565 there, read straight into guest memory (pixel
   by pixel on the CPU it was a third of Motorhead's race). The depth buffer is read now;
   `GlideExt::late_depth` lets a game take it a picture late without waiting for the GPU (only
   where that is not seen: Motorhead's lights' halos), and `glide::depth_at(points)` reads
   only the points a game tests.
4. **Hot game functions in Rust (rule 2, section 0).** If the profile shows a game function
   with a large share (Nuclear Strike: two projections about 11 %, three polygon renderers
   about 15 %), write it as a hook in Rust, **identical**: the same operations in the same
   order, the same x87 rounding (under 0xc7f the SSE rounding set to truncate and every result
   cut to 24 bits, under 0x27f double, rounded to float when stored), and keep the original's
   quirks (registers it sets on the side, state it writes to guest memory). A check switch runs
   both and compares them (results, memory written, registers). Only take it over when nothing
   differs over millions of calls. Cases you do not rebuild (data not loaded yet) call the
   original.
   Not worth it: functions whose cost is the algorithm (inserting into a sorted list), not the
   translated code.
5. **Batch the drawing.** State the game changes per primitive (alpha test) belongs in the
   vertex data, not in uniforms that end a batch. A batch only ends at changes that really
   need it (blend, chroma key, filter, clip). glFlush only when a second thread draws. Collect
   uploads instead of doing them row by row.
6. **Take the buffer swap off the game thread.** SwapBuffers cost 0.4 to 0.7 ms per picture in
   the driver (about 15 % at 200 fps). That is why the kit shows Glide pictures from a present
   thread of its own (`window::present_later`, shared context). At the buffer swap the picture
   is copied on the GPU into one of two textures of its own, a fence is set and the picture is
   handed over. The present thread lets the GPU wait for the fence, draws into the window and
   swaps. To switch it off for comparison: `--present=0`.
7. **Pacing with sleeping and spinning** (`tween::Pacer`, `sleep_until`). A sleep lasts up to
   1 ms longer than asked for, so the last 1.5 ms are spun (240 fps: gaps between pictures of
   4.0 to 4.4 ms instead of 3.7 to 4.7).

**Done when** the game runs well above the screen's refresh rate without effects (the goal is
a multiple of it, so the effects have room), all check switches run without differences and the
profile no longer shows a single item over about 10 % that could sensibly be replaced. Only
then go to section 11.

## 8b. Frame rate: fixed logic, pictures in between

Old games compute their logic for a fixed frame rate (often 30 or 60, PlayStation ports 60).
Never simply unlock the frame rate. A lot of logic counts frames instead of time, or takes
whole frames out of a time step (`dt >> 8`, `dt / step` with the rest thrown away). Above the
intended rate, explosions in Nuclear Strike never stopped, missiles left twice as much smoke
and the hook's autopilot never took a step (`256 / 0x114 = 0`). Instead
(`win32::platform::tween`, examples: Future Cop's `fps.rs`, Nuclear Strike's `pictures.rs`):

1. **Fixed logic.** Find the game loop (reads the clock, waits for the frame) and call
   `LogicClock::frame` at the start of every logic frame (a hook on the clock function, only
   from the loop: check the return address). The game's clock then moves exactly one frame
   per pass. With that the game runs like the original. Call `input_clock::logic_frame` there
   too (and `input_clock::start` at a level's first frame), and keep every clock the logic
   reads on that grid (Ignition: its ms clock in the race), or replays diverge. **Test first**,
   then go on.
2. **Find the drawing part of the loop.** What is logic, what is drawing? Often they are mixed
   (Nuclear Strike: one pass moves the objects of a tile, the next draws them). Drawing code
   sometimes does logic too (a rotor keeps turning while it is drawn).
3. **Interpolate, one frame late.** Every picture, including the one of the logic frame
   itself, shows the game between the last two logic frames (`LogicClock::alpha`). Camera and
   objects (position, rotation matrix) are only put there *while drawing* (hooks on the
   drawing functions) and put back afterwards, so the logic only sees its own values. Whatever
   moves an object itself while drawing (a load on the hook) keeps its position. Rotations go
   through quaternions (`mix_rotation`. Mixed element by element, a fast rotor turns into a
   fan). Do not interpolate jumps (respawn, camera cut).
4. **Pictures in between.** In `LogicClock::frame`, before the wait, only the drawing part
   runs (buffer swap, terrain, objects, HUD, ordering table) as a picture of its own.
5. **Undo side effects.** After the buffer swap `Statics::save`, after drawing `restore`: the
   game's static data (random generator, helper matrices, counters, HUD state). Exceptions go
   in `left`: lists of a memory manager whose entries live elsewhere (put back, they destroyed
   the heap), and the game's notes of the graphics state ("colour combine is 5 now"): Glide
   keeps what the picture set (LESSONS, Game logic and frame rate). If the picture also changes
   the heap, put back `heap_range` with a second `Statics`, and its bookkeeping with
   `heap_keep(true)` before and `heap_keep(false)` after. A logic frame whose own picture is
   drawn again at once need not draw: `glide::set_discard(true)` around it. While drawing, `hold_turn(true)`. Otherwise other threads run (audio timers) and
   their changes are lost too. With the heap put back, also `let _memory = hold_memory();`
   from before `save` until after `restore`: imports run without the turn, and a loading
   thread's ReadFile would be undone (LESSONS, Threads).
6. **Data that drawing prepares for the next frame** (terrain with two buffers): pictures in
   between draw from the state before the logic frame's picture was drawn (save it before,
   put it in for the picture in between, put it back afterwards). Otherwise the picture smears.
7. **Camera from the game's finest values.** Many games keep angles more exactly inside (16.16
   fixed point) than the camera they build from them (whole 1/4096 turns). In a curve the
   camera then turns unevenly (7, 8, 6, 8 per frame), and a camera circling the player at a
   distance jumps along: the picture shakes in curves, even with perfect interpolation
   (Nuclear Strike: `StrkCam_Update_` keeps `[0x52301c]..` in 16.16, `Camera_SetYPR_` gets
   `>> 16`). The fix, for display only: per logic frame remember the point being followed
   (the camera's place minus its offset, computed with *the game's matrix*, not one of your
   own, whose rounding times the distance adds noise again), interpolate the fine angles in the
   picture, build the matrix yourself in floating point (copy the formula from the game's
   matrix function and check it against its result) and place the camera from the remembered
   point. To recognise it: log the camera's and the player's place per logic frame. If the
   camera's steps vary and the player's do not, the cause is in the logic.
8. **Your own pause (overlay menu) like the game's pause.** If a menu of your own stops the
   logic, the fixed logic clock must not fall behind the game's clock (`clock`, GetTickCount)
   by the length of the pause. The game reads both. Nuclear Strike's Esc menu sets the mission
   start from the real clock when it resumes (`strikeClockPause_`). The mission time from the
   lagging logic clock then ran backwards, and a time step below 0 made `Slerp_` run about 4
   billion times: the game froze. The right way is to copy the pause the way the game does it.
   After the pause the logic clock jumps forward to the real clock (in whole ticks of the
   game), and the start times the game subtracts its time from (mission start, last tick) move
   on by the same pause. Test: open and close your own menu, then the game's pause menu.
9. **A late logic frame keeps its length.** If the game's wait loop finds its frame a few
   ticks late (a picture or a sleep ran over), the game takes the longer time as its time
   step but moves player and camera the same distance per frame: a stutter. For slightly late
   frames the clock returns the tick that was due, and the next ones catch up (Future Cop
   `fps.rs`: 1 to 7 ticks late).
10. **Pictures keep their own pace.** Do not restart the schedule of the pictures in between
    at every logic frame (otherwise only whole pictures fit in: 60 fps became 75). The logic
    frame's picture counts as one of the rate and waits for its slot. At most 2 periods ahead
    (the game's clock jumps back after a pause).
11. **Measure with a picture log.** For every picture shown: the picture time *and* the game
    time it shows. Uneven steps of the game time stutter even with pictures on time
    (future_rust_cop `framelog.rs`, `tools/framegraph.html`, which also reads CapFrameX).
12. **Measure what the renderer uses, not what you set yourself.** Your own interpolated
    values can run smoothly while the renderer draws from another copy. For every picture,
    after drawing (before putting things back), read the values it really used (the object's
    world matrix, the camera matrix the renderer built) and plot the object's place in the
    camera picture over display time. A saw tooth in it is the stutter. Counter tests with a
    shifted value can mislead: Recoil's tank did not vanish because it was drawn there, but
    because its bounding sphere was computed again and it was culled.
13. **World copies and hierarchies.** Many engines (Recoil: Zipper's, like MechWarrior 3)
    keep for each object its own placement *and* a world placement it is drawn from. The world
    placement of a root is often written by the logic, that of the child parts by the
    renderer, but only for nodes marked as changed, so only in the logic frame's picture. Then
    interpolate the root's world placement in every picture too (only where it equals its own:
    effects like exhaust trails, whose world placement the logic sets separately, otherwise
    became long streaks) and compute the children's yourself by the renderer's rule (check it
    against its result). After the picture, compute everything again from the newest values,
    do not write remembered world values back. A child's are one frame old when remembered,
    and written back it fell further behind frame by frame (object and picture drifted apart).
    Leave alone children whose world placement the logic moves itself (effects). You can tell
    them because they do not fit the rule or the logic changes them.
14. **Pictures on the screen's beat.** Wait first, then show (`GlideExt::before_shown`). If the
    pacing waits only after showing, the logic frame's picture, which takes longer to compute,
    is late every time. Your own clock drifts against the screen's: a picture for every two
    refreshes (240 on 480 Hz) landed near the boundary sometimes one refresh early, sometimes
    late. `frame_limit::pace` gives every picture its refresh of the window's display
    (`vblank::grid`, `Pacer::pace_on`): swapped halfway before it, drawn for its time
    (`Pacer::next_shown`). `frame_limit::period` is the period for `LogicClock::frame`. A port
    that waits before it draws a picture (the turn handed over) counts back from
    `Pacer::next_swap`, not from `next_shown`: that is the refresh, half a refresh to two after
    the swap, and every picture would be begun too late (rustemonium `frames::wait`).
15. **Never a time step shorter than the game was made for.** Giving the game the real time
    since the last picture as its step (whole milliseconds at 900 fps) keeps its clock right
    but not its logic: POD's fixed-point physics stopped the computer's cars and made every
    touch a heavy crash at steps of 1 to 4 ms (collision speeds are distances divided by the
    step). Find the smallest step the original allowed (POD clamps to 700/65 ms) and make it
    the logic's frame; a picture rate below it gets a logic frame per picture instead.
16. **Loops that take the time after the logic, pictures that swap first.** If the loop
    reads its clock after the logic (POD: logic, time step, HUD, swap, clear, scene), the
    pictures in `LogicClock::frame` are drawn with the next frame's logic already in memory.
    And a picture that swaps first (shows the one before) is shown itself a swap later than
    `Pacer::next_shown` at the check in `frame`: it can land after the next frame is due
    (alpha cut to 256, the race stood still for a picture, 144 pictures a second came out as
    90 with jumps). Measure alpha against the shown time yourself, up to 512, and above 256
    interpolate from the newest noted frame towards the memory's values (rust_pod_gold
    `frames::alpha`, `pictures::draw`). The frame's own drawing swaps first too, and for it
    the memory holds nothing newer: tell `LogicClock::frame` so (`swaps_first`), or above the
    logic's rate it stands at the newest frame every few pictures (POD's issue #22: 120
    pictures, 90 frames, every fourth picture moved half as far; found with a log of the
    camera's way per picture, the times between the pictures were even). Also check that a picture really swaps: one that
    only draws over the back buffer is never shown, and a picture log looks perfect anyway.
17. **Time to react.** The pictures show the game a frame late, so what the player answers to is
    a frame older than what the logic checks. Do not add to it: input has to reach the very next
    logic frame. A game that takes one message a frame after its logic sees a key a frame
    late; after `input_clock::logic_frame` run its message round while `user32::key_due()`
    (`user32::keys_frame()` before), and leave it out in the logic frame while
    `user32::key_held_back()`. Actions with a window of a few frames (a double jump near the top)
    should also count when the frame on the screen was still in the window, the one before the
    logic's (rustemonium `frames::take_keys`, `jump.rs`). Not for a demo's recorded input.

What the faults look like: streaks (something is not drawn in pictures in between and the game
does not clear the screen), fans (a matrix mixed element by element), missing sounds (changes
of other threads put back), a crash after a memory request of 0 (heap lists put back), the
controls hang (the logic gets interpolated values, or a time step becomes 0), shaking only in
curves (camera from whole-number angles: point 7), freezing after your own menu and the game's
pause menu (the logic clock lags: point 8), an object lags behind and jumps ahead while its
surroundings do not, invisible on screenshots (it only moves in the logic frame's picture:
point 13, or pictures land on the wrong refresh: point 14).

## 8c. Widescreen (Hor+)

The goal: see more on the left and right, nothing stretched, and the HUD stays unstretched (in
the 4:3 middle or at the edges). Examples: future_rust_cop `wide.rs`/`walker.rs`,
nuclear_rust_strike `wide.rs`.

1. **Find the projection's x scale.** Many games have separate scales for x and y (Nuclear
   Strike: `View_SetWindow_` computes them from the view window, all projections read them).
   Multiply this x scale by k = (4/3) / aspect ratio, together with values the game derives
   from it (clip margin, right clip bound). If there is no such scale, multiply the camera x
   by k before every projection and every visibility test (Future Cop). If x and y share
   one scale (a focal length: Motorhead's camera +0), multiplying it by k makes the picture
   lower by k as well: draw the 3D in `View::Tall(1 / k)` instead of `View::Full` (1 / k
   times the frame's height around its middle, cut to the frame), which puts the height back.
   Check it: the same moment at 4:3 and wide, an object's height in pixels must be the same.
2. **Draw wide.** The Glide target gets the window's aspect ratio (`glide.rs`
   `resize(aspect, h)`), and the 3D picture is stretched over the full width (`View::Full`).
   Because the x scale is narrower by k, the proportions are right again.
3. **Recognise the HUD.** Draw the HUD's primitives in `View::Hud(0.5)` (the 4:3 middle). How
   to recognise them depends on the game. Future Cop does it through the display list
   (`walker.rs`). Nuclear Strike uses the primitives created during the HUD function (the
   allocator hooked, addresses in a set that is emptied when the HUD starts) and those under
   another view window (message window). Switch while drawing each primitive.
   **HUD at the edges, and larger.** Players want the corner elements (speed, times, map) at
   the window's edges, and the HUD larger at high resolutions. Wrap the game's function that
   draws them in `glide::hud_part(Some((HudPart::Corners { edges }, scale)))` ... `None`: each
   triangle wholly in the screen's left or right third goes to that side's corner (top or
   bottom by its half), at the frame's edge, drawn `scale` times larger around the corner; the
   others centred, larger around the screen's top, middle or bottom (`View::Scaled`). A
   triangle is placed by its box, so both triangles of a quad go together. For one message
   (a countdown, "Wrong way") `HudPart::Middle`: its first triangle places the whole call.
   Leave out markers projected from 3D (names over cars): they must stay over their object.
   Offer both in the settings menu (Motorhead `wide.rs`: "HUD at the edges", "HUD size").
4. **While the HUD runs, the 4:3 scale.** The HUD reads the projection scale too (sprite sizes,
   markers). HUD markers projected from 3D positions and drawn unstretched land, with the 4:3
   scale, exactly where the stretched 3D picture shows the object. If their positions were
   already computed in the (narrow) 3D pass, they have to be moved (Future Cop `to_screen`:
   x' = cx + (x - cx) / k).
5. **Widen visibility.** Whatever the game sorts out in advance (tiles in front of the camera,
   view cone) is made wider by 1/k. Careful: amounts the game allocates memory for at level
   start (Nuclear Strike: the tile count for TileMgr) must be sized for the widest expected
   ratio (at least 16:9), and later only widened up to that.
6. **Wide only in the game.** Menus, videos and text stay 4:3. Wide only while 3D or HUD is
   drawn (Nuclear Strike: HUD drawn within the last 250 ms), and set the aspect at every swap
   for the next picture. With pictures in between (8b), make changes to static data before the
   picture is saved, otherwise writing back undoes them.
7. **Screens of their own stay 4:3.** Switch everything with its own frame over the whole
   screen (mission menu, cockpit HUD with a smaller 3D window) to 4:3 before it draws: hook the
   function that switches to it. If the game draws the frame only once and afterwards only the
   changed parts, set its "draw everything" flag after every time the render target is created
   again (LESSONS, Drawing once).
8. **The first picture after a screen change.** The frame gets its shape (`GlideExt::aspect`)
   at the last swap. After a long load that answer is old and the level's first picture is
   4:3: call `glide::refit` before it is drawn.

**Done when** in a 16:9 window the rotor or the wheels are round, the terrain reaches the edges,
HUD and message window are unstretched and menus stay 4:3. Check: switch on and off, the pause
menu, target markers over enemies (first see whether the HUD projects anything at all), all of
the game's HUD modes in every game resolution, and changing window size and MSAA while the game
runs.

## 8d. Getting around the game's locks

If the game allows something only in one resolution or configuration (Nuclear Strike: cockpit
HUD only at 640x480), the rest is often already general (positions by screen size). Then skip
the check before compiling: `Game::code_patches` gives (address, old bytes, new bytes), for
example a `jmp` over the check and `nop`s. Find every place (`rtools dis`, look for the compared
values like `280h`/`1E0h`), otherwise something prepared is missing and the game reads null
pointers. Patches to memory (`on_start`) do not reach code that is already compiled.

## 8e. Vsync

`gl::set_vsync(true)` sets the swap interval to 1 (from the next swap on). It is a setting of
its own, not tied to the frame rate (with G-Sync you often want it off). The pacing stays with
the port (`platform::frame_limit` has vsync and a frame limit as settings, and `pace` for a
game whose logic takes its time step from the clock). The swap waits only while
another picture is pending, so neither its return nor its end tells when a refresh was
(LESSONS, Vsync): `pace` takes the refreshes from the display itself (`vblank.rs`). With a picture
each refresh in fullscreen the swap paces and the driver keeps one picture ready
(`gl::set_queue`, from 100 Hz on).

Logic at a fixed 60 Hz on a 60 Hz display (a 59.94 Hz TV): no pictures between, a logic frame
each refresh. While `frame_limit::locked(60.0)`, call `LogicClock::step` instead of
`LogicClock::frame`, draw the newest frame as it is (no `alpha`) and call
`frame_limit::pace_locked` at the swap. Displays with a variable refresh (G-Sync, FreeSync)
have no even refreshes: the swap or the clock paces there.

## 8f. The port's own settings menu

`platform::options`: a menu of the port over the game (an overlay in the style of the dialogs),
on `Game::options_key` (F10. The game does not see the key, so choose one it does not use). The
game gives its pages with `Game::options`. Without pages there is no menu. Ready rows:
`fullscreen`, `window_size` (resolution), `anti_aliasing`, `textures`, `frame_rate_display`,
`vsync` and `max_fps` (`platform::frame_limit`, for a game whose logic takes its time step
from the clock: call `frame_limit::pace` at each swap), `pad_dead_zone` (the gamepad's sticks).
Your own with `Row::on_off` / `Row::choice` (use and save values at once, mostly with
`Setting`). What a game needs depends on the game: widescreen only with 8c, effects only once
there are any, the gamepad layout. A 2D game (its screen enlarged to the window): `scaling`
(`display::Scaling`, REG_DWORD `Scaling`: Sharp, the default, every pixel a square with hard
edges at any factor, a window pixel across an edge mixed by area; Whole, whole factors only
with the rest black; Smooth, bilinear; overlays over a 2D frame are enlarged the same way).
The menu's words (titles, names, notes, the kit's own choices and help lines) go through
`Game::text` (`options::word`): a game in another language translates them there, as the
dialogs' words.

While it is open, `window::pump` waits in it. The game stands still and the guest's clock is
set back afterwards (GetTickCount, timeGetTime, QPC and RDTSC do not move on: RDTSC reads the
guest clock, `rt::set_rdtsc_clock`; Pandemonium's only clock is RDTSC). The fixed logic clock
(`tween::LogicClock`) jumps to now afterwards, without catching up. If a game reads both clocks
in the mission, check the pause as in 8b, point 8 (mission time, timers). The game still gets
keys and buttons that are released, but not the mouse movement for DirectInput. Test: open and
close the menu in a mission and in the main menu. The game's mission clock must not move on by
the length of the pause.

Bindings: `Row::bind(name, note, text, bind, clear)` captures the next key after Enter
(`Bound::Key`, a DirectInput code, its name from `dinput::dik_name`) or the next pad button
(`Bound::Pad`, a number from `dinput::CONTROLS`). Delete clears it. Long pages scroll in smaller
text. It is best to change the keys in the game's own table (where it reads them, and save them
there: `advapi32::set_value_at` for a key other than the port's, see rustcoil `controls.rs`).
The pad works the menu itself (D-pad, A, B, X, LB/RB for pages, Start closes). Buttons in the
mission work as in rustcoil `gamepad.rs` (`Pad::buttons`, pressed as the command's key).
Analog controls (a racing game): find the function the game asks for a control's strength
and hook it, answering from `Pad::stick` and `Pad::triggers` (0..1, recorded as
`pad@RT=0.4`); a squared stick steers less twitchily (motorhead_rust `pad.rs`).
A game that reads joysticks through winmm (joyGetDevCapsA, joyGetPosEx) gets pad n as
joystick n (`dinput::JOY_IMPORTS`; with one pad there is no joystick 1): axes 0...65535,
buttons A B X Y LB RB Back Start L3 R3, the D-pad as the hat. `Game::joystick_axes` puts
values on the axes (default: left stick X/Y, triggers on Z; POD: the triggers as pedals on
Y, where its "Wheel" takes gas and brake).
`Pad::stick` is raw, without a dead zone: your own bindings take it off once with
`dinput::out_of_dead_zone` (setting `PadDeadZone`, 10% by default, row `options::pad_dead_zone`).
DirectInput and the default winmm axes do so already, DirectInput with the game's own dead zone
if that is larger. Menus that know the keyboard: `Game::pad_keys`
makes the first pad's buttons keys while the game returns them (POD: D-pad and stick as
arrows, A Enter, B Escape; empty while a race runs, which a hook on its per-frame steering
tells).
`Game::pad_buttons` changes which buttons the game sees (Motorhead's menus confirm with the
first button: A is reported there). `Game::pad_start` decides what Start is: Escape (pause,
the default), Enter in the game's menus, nothing while the game waits for a control to assign
(then the game can bind Start as a button). A game's own control options that take the
joystick's buttons: give each pad button a code the game does not use and a name for it
(motorhead_rust `controls.rs`: codes 0xe1..0xe8 shown as "Pad A", "Pad Start"), so every
button can be assigned there. In menus: D-pad as arrows, Select as Escape; a game's sliders
moved per frame step too fast with a held button: one tap one step, then a pause and a ramp
(motorhead_rust `controls::menu_step`). The log describes every pad once (name, vendor and
product, gilrs' mapping, the codes of RT/LT and the Z axes) and a trigger's first move: what
a player's report of "triggers do nothing" needs.
Pads and players: player 1 takes the first pad and player 2 the second unless the menu
chooses (`options::player_pad(p)`: Auto, None or one of the pads connected; a chosen pad away
is never replaced by another); `options::swap_pads()` swaps the first two and
`options::steam_input()` leaves out a PlayStation pad Steam Input shows a second time. Put
these on a Controls page. In menus one pad works them at a time (the first to press a menu
button or move its stick, until it lets go), and Start comes from that pad there; in play it
is player 1's.
A game without a second player at one screen (no split screen, no coop): `Game::pads_as_one`
true. Then every pad works the game's pads together (buttons and Start from any, each stick
and trigger from the pad that has it out furthest, vibration on all), so a second "gamepad"
that is none (Steam's virtual pad, a HID device, the same pad seen twice) cannot take the
real pad's place: the pad worked in F10 but not in the game (motorhead_rust issue #13). A pad
chosen for a player in the menu stays that player's only one.
Vibration: the port says when (`dinput::rumble(player, weak, strong)`, 0...255, holds until
the next call; the game's force feedback, or where another version of the game vibrates; see
future_rust_cop `rumble.rs`); the kit sends it through gilrs (Windows.Gaming.Input with
strong and weak swapped, as an Xbox One Elite pad had them; evdev; IOKit) or the DualSense's
own output report. `options::vibration(p)` turns it off per player.
A game's own DirectInput force feedback works without the port: the pads report it
(`force_feedback.rs`), constant forces and ramps move the big motor, periodic effects the small
one (an endless one only beyond its lowest strength while it plays: a wheel game's steady road
shaking), conditions (a wheel's spring) nothing. The settings menu, Unacquire and a pause of the
game's stop them. `options::road_rumble()` turns the steady part of the shaking down (bumps stay).
A game that makes effects but never plays them (Future Cop) stays still: give it `rumble` where
another version of it vibrates.
Racing wheels (`wheel.rs`): `options::wheel_steering()` learns the steering by turning the
wheel (any axis, either way round); it becomes that device's left stick x, linear and without
the dead zone (`Pad::wheel`; `Pad::left_stick` takes the dead zone off a pad's stick only), fully
out at `options::wheel_turn()` of the wheel's lock. Its pedals and buttons are no pad's: a
binding row gets them as `Bound::Device` (moved past half while the row waits; a pedal any way
round, by its rest). The port keeps them (`wheel::to_bytes`, `from_bytes`, a REG_BINARY per
binding) and hands all of them to `wheel::set_device_controls`; `Pad::device[k]` is then each
one's value (0...1, recorded and replayed as `pad@D0=0.5`). A device with a pedal bound gives
no triggers (its clutch is often one of them). The wheel's forces (`wheel_force.rs`, Windows:
DirectInput 8, exclusive while the window is in front; Linux: evdev): a centring spring and the
pad's motors as shakes, each with its own strength (`options::wheel_centring()`,
`options::wheel_effects()`; not `vibration`). Example: motorhead_rust `pad.rs`. The launcher
leaves binding and learning rows out (pads are read in the game).
Button pictures: bindings whose text is made with `options::pad_names(mask)` show each pad
control as a picture when the game gives two atlases (`Game::pad_glyphs`: Xbox and
PlayStation PNGs, the layout in its doc), else by name; `options::button_pictures()` chooses
Auto (by player 1's pad), Xbox or PlayStation. The pictures are the game's own art: never
official platform artwork.
A game whose pause is its window's menu bar (SetMenu; Pandemonium: Game, Options, Password):
the kit shows no menu bar, so after Escape the game waits for good. `Game::menu_bar` returns
`MenuBar::Shown { back, hidden }`: while the game has a bar set, the window shows it as an
overlay menu in the settings menu's look (its menus as pages, Left/Right between them, each
command a `Row::command` that posts WM_COMMAND), by keys, mouse and pad; Escape, B and Start
choose `back` (Resume). `hidden` leaves out commands whose dialog does not work here (one with
the game's own control classes, which our dialogs show empty: OK would save empty values).
The look of all overlays (the game's dialogs, F10, the menu bar, the pad's focus frame):
`Game::palette`, a `Palette` of ARGB colours (default `Palette::BLUE`); measure the game's
menu screen for it (rustemonium: violet panels, gold frames, magenta buttons, text shadow).

## 8g. The launcher

`crates/launcher` (egui): a program next to the game's that installs the game from a CD image
the player picks (`setup::install_image`; one found in `game_files` or next to it is offered)
or from the game's CD in a drive ("CD in D:\" for each drive with a disc, "Drive" for a drive or
a folder with a copied CD: `setup::install_disc`; the game's CD in a drive is offered too),
shows the pages of `Game::options` as tabs (outside the game: each row's choices and the one
saved, `Row::saved_choices` / `choose_saved`, saved at once; before the game is set up too:
into `game_files/<Identity::folder>`, made at the first change, where the install puts the game
later, as in rustcoil), backs up and restores the game
folder's saves and settings (registry.txt, savestate, `Identity::game_files`; into `backups/`
next to it, the replaced files backed up first) and starts the game (Play), then closes. Its
own file: `launcher.cfg` (the image). The game's tools go in as extra tabs (`Launcher::tabs`).
`Identity::game_files` takes names and endings (`*.sav`: saves under names the player gives
them, `setup::matching`), so backups hold them. Every word of the launcher and the start
window's fixed lines go through `Game::text` (a sentence's `{}` are filled in order: a
translation keeps them, Granny's `src/german.rs` with its test); `setup`'s error messages are
still English only. `--tab=2` shows a tab at the start (to look at one by screenshot: posted
clicks do not reach the window).

What it does is the kit's; how it looks is the game's: `launcher::Look` (fonts and style,
background, panel, tabs, buttons, sections, dialogs), every method with egui's plain look as
default. The template's `launcher/src/look.rs` is where a port draws it in the style of its
own menus (future_rust_cop's launcher looks like Future Cop's menus). No picture or font of the
game goes into it.

Rows that need the running game (the pads connected now, guest memory, the window) are
`Row::run_only`: the launcher leaves them out, and binding rows too (keys and pads are read in
the game). The rest of a row's functions must work with only the registry.
A row for a setting the game keeps itself (in memory, saved over ours when it leaves its
menus) is `Row::launcher_only`: the F10 menu leaves it out (ultimate_race_rust's 3D
accelerator).

The template's launcher is a workspace of its own (egui's dependencies stay out of the game's
Cargo.lock), using the game crate as a library (`src/lib.rs`: `GAME`):
`cargo build --release --manifest-path launcher/Cargo.toml`, and ship `<game>-launcher` next to
the game's program. `launcher::Plain` is egui's own look, for a port that has none yet.

## 9. Sound, video, network, installation

- DirectSound and PlaySound: done (`dsound.rs`, mixed on cpal).
- MPEG-1 videos through DirectShow: done (`dshow.rs`, `mpeg/`). Smacker: compile the
  `SMACKW32.DLL` that comes with the game along with the EXE (`Game::dlls`, with a base
  outside our heap, see motorhead_rust). Its sound goes through waveOut (`waveout.rs`, into
  the mixer's stream). AVI through Video for Windows: done (`avi.rs`: AVIStreamRead with
  ICDecompress as Recoil, AVIFileOpenA with AVIStreamGetFrame as POD; Cinepak, Indeo 4 and 5;
  MS ADPCM sound through waveOut, `adpcm.rs`). Games that check SYSTEM.INI [Drivers32] for a
  codec find the ones we decode (`avi::codec_driver`). Bink is still missing.
- DirectPlay (TCP/UDP): done for what Future Cop needs (`dplay.rs`).
- Installation: `Identity::required` (what must lie next to the EXE), `game_files` (what moves
  along: sounds, fonts, save games), `video_marker` (a file in the CD's video folder). Setup
  takes a CD image (.cue/.bin, .iso, .img, .mdf, ISO 9660/Joliet or UDF, also 2448-byte sectors
  with subchannel), the CD in a drive (`setup::found_disc`: a drive whose disc holds the EXE of
  a known version, copied file by file under `.part`, the EXE last), a copied CD or an
  installed game folder. If the CD holds the game only in
  an InstallShield archive (data1.cab, maybe data1.hdr), `cab_left_out` gives the file groups
  that are not installed (uninstaller, drivers, the videos if the CD also has them loose.
  `rtools iscab data1.cab` lists the groups). Setup then unpacks the archive itself (file by
  file under `.part`, the EXE last), also to supply files an installed game lacks (MFC DLLs in
  the Windows folder). Only an EXE with a known SHA-256 counts (launchers often have the same
  name, like Recoil's `Westwood\RECOIL\Recoil3Dfx.exe`). A CD check that looks for a video file
  is better passed with `code_patches`, so the game also runs without videos (Recoil
  0x42e78a). CD music: taken once from a .cue with its .bin files as Ogg Vorbis into
  `game_files/Music` (`music.rs`: `trackNN.ogg`, `tracks.txt` with every track's type and
  length written last; `setup::music` at the launcher's install and at every start while it
  is missing: the .cue in `game_files` (6 levels deep) or next to the program), or read raw
  from the game's CD in a drive (`cdrom.rs`: Windows IOCTL_CDROM_READ_TOC and RAW_READ on
  `\\.\D:`, Linux CDROMREADTOCENTRY and CDROMREADAUDIO on the device /proc/mounts names;
  `music::from_disc`: one track after the other, each encoded on its own thread while the next
  is read, a track to the next one's start as a CD player plays it; a failed run of sectors is
  read again sector by sector). A copied CD has no music (its audio tracks are not files).
  `music::tests::disc_as_image` checks `from_disc` against a disc made of an image's tracks.
  After that the image or CD is not needed for the music; `cdaudio.rs` plays only these files. The CD device answers `mciSendCommandA` and
  `mciSendStringA` ("open cdaudio", "set cdaudio time format msf", "play cdaudio from .. to
  ..", "status cdaudio ..."). The string form knows only the device type `cdaudio`, no
  aliases. CD music and the game's sounds are one digital sum (a sound card added them after
  its converters): a limiter after the mix (`Limiter` in dsound.rs, 2 ms lookahead) keeps it
  under full scale. Without it, loud CD tracks (Ultim@te Race Pro's reaches full scale) with
  the game's sounds on top were cut off hard and crackled.
- An InstallShield 3 installer (`DATA.Z`, each file packed with PKWARE DCL "implode"):
  `Identity::z_archive` names it on the CD (below the edition's folder), setup installs its files flat into the game
  folder (`isz.rs`; `rtools isz <archive>` lists it, `rtools iso <image> --cat <path>` prints
  one file of an image).
- Several CDs: `Identity::editions`, one `Edition` with the CDs' volume labels in order. Setup
  finds the other images from the first (`setup::find_discs`: next to it and in its sibling
  folders, by label), the launcher lists them and keeps their paths (`disc1=` ... in
  `launcher.cfg`, `setup::saved_images`). The big data can stay in the images (`Game::mounts`,
  section 4).
- Editions (Granny's German CDs and the English "Dementia": other labels, another folder on
  the CDs, another build of the EXE): an `Edition` each (name, title, the names of its EXE's
  versions, labels, `cd_dir`). One is installed at a time. `setup::edition()` is the one the
  saved images are, else the installed one, else the first; `z_archive` and `Target::Disc`
  paths are below its `cd_dir`. When the image of CD 1 is another edition's than the installed
  EXE, `setup::change_edition` (at every start) moves the installed one's files into
  `aside-<name>` in the game folder (the player's files never over one another; nothing is
  deleted but the compiled code), installs the other from its archive and brings its saves
  back. The launcher changes over when the player chooses a CD of another edition and shows
  `Edition::title`; `Game::text` can ask `setup::edition().name` for the language. The other
  EXE's map: `rtools vermatch` (LESSONS).

## 10. Difference test and release

- Difference test against Unicorn (checks every function against a real x86 emulator): still
  in the future_rust_cop repository (`src/bin/difftest.rs`), not in the framework (see
  PLAN.md).
- Release: set the version in `Cargo.toml` and push a tag `v0.1.0`.
  `.github/workflows/build.yml` builds Windows and Linux and makes a GitHub release.

## 11. Modern effects (after 8a)

Examples: future_rust_cop and nuclear_rust_strike (`ao.rs`, `lights.rs`, `shadows.rs`,
`bloom.rs`, `heat.rs`, `zbuffer.rs`, `particles.rs`). The basis is a depth per vertex (Glide
vertices mostly have none, so take it from the game's projections). Recognise effects by the
game's functions, never by colour (LESSONS, Modern effects). Every effect is a setting that can
be switched off, and each one is measured on its own.

The order in Future Cop: perspective-correct textures (from the same depth), a depth buffer
(the game only sorts roughly: terrain first, only opaque things write depth. LESSONS, Depth
buffer), SSAO, dynamic lights, shadows (a shadow map from the game's triangles, with a "ring"
for things just outside the picture. LESSONS, Shadows), heat shimmer, bloom, HDR with tone
mapping. Graphics glitches are fixed even if the original has them. Do not spend time proving
that it does.

Wobbling polygons (as on a PlayStation): many games of the time project their vertices to
whole pixels, so every vertex jumps from pixel to pixel as the camera moves. Check what Glide
gets (x and y with no fraction). The fix in rust_pod_gold (`subpixel.rs`): hook the projection,
let it run, compute the exact places again (keep the fraction, use an exact 1/z where the game
takes a table), and give them back through `GlideExt::vertex` (the vertex's address,
Glide's x, y and oow in, the exact place out; match by the whole pixel and z, as oow is mostly a constant / z). The game's
own clipping makes new vertices from whole pixels: each lies on an edge of the polygon it got,
so put it where the exact edge crosses the view's edge. A sky or other fixed-point paths need
the same. A setting (on by default), off for the original look.
The whole pixel alone does not tell a polygon's corners apart: small polygons (a figure's shoes)
have two corners at the same pixel, both got the first one's exact place, and gaps opened to the
next polygon (Pandemonium). Tell them apart by the GrVertex's address (where the game's drawer
builds each corner, often on its stack) and keep the pixel as a check. Look for an order of its
own for mirrored polygons. Count the vertices not placed exactly: it should be 0.

"Textures" in the settings menu does nothing in a game that never filters (no
grTexFilterMode in `--trace-api`: point sampled). `GlideExt::filter_all` filters all its
textures (Pandemonium). A background put together from small tiles then shows every tile's edge
as a hard line, each tile being a texture of its own: hook what draws it, `glide::tiles(true)`
before and `glide::tiles(false)`, `glide::smooth_tiles(texel, shift)` after, only when
`glide::filters_all()` (`smooth.rs`: filtered as one picture; `shift` is the scroll's fraction
in a picture between frames).

Bloom is in the kit (`bloom.rs`, from rustcoil). Call `glide::bloom(rows)` once the 3D views are
drawn and before the HUD, with the view's rows (rustcoil `cut::bloom`). Add the row
`options::bloom()` to a page (setting `BloomLevel`: Off, Low, Medium, High). Only effects glow:
glide draws a glow mask beside the picture. A primitive that is blended and writes no depth
(fire, explosions, shots, the glow of lights) writes its alpha there, every other one writes 0.
Check first that this holds for your game: leave out exactly these primitives in a test
(`flush`) and look at what goes missing. In Recoil only the effects went, sky and sand stayed.

Geometry of your own in the game's picture (rust_pod_gold's sky to the horizon, `sky.rs`):
write GrVertex records into guest memory (`alloc`) and draw them from a hook, where the game
draws what they belong to. `glide::draw_triangles` draws them with the state the game set (its
texture, combine units, depth test). `glide::draw_blended` lays their iterated colour over what
is drawn, blended by their iterated alpha: no texture, depth tested as the game set it but not
written, so it shows exactly where triangles of the same depth did (a fade, a haze). With
bloom on it counts as a glow (blended, no depth written). `glide::texture_average()` gives the
bound texture's average colour (cached until it is downloaded again).

Gaps in the level (a face the level lacks, cracks between polygons) show the clear colour.
`glide::fill_holes()` once a view is drawn (before the HUD, the view's clip window still set)
gives pixels no primitive covered the colour around them (`fill.rs`, pull-push over mipmaps).
Glide keeps the coverage in a third attachment (blended with MAX; needs GL 4.0 or
ARB_draw_buffers_blend, else nothing is filled). Find the gaps first with a loud clear colour
(set it in `buffer_clear` for a test) and count its pixels in screenshots. A setting, on by
default (POD Gold: `FillGaps`).

Settings the player (or a developer while testing) switches are a menu box (stored in the
registry), temporary ones a command-line argument, cheats a Cargo feature for test builds
(`--features cheats`). Never an environment variable (section 0).

---

## When something hangs or crashes

1. Crash: the message names the function and address → `rtools dis <exe> <address>`.
   With `--sample` the compiler keeps the guest places and the message also names
   the guest instruction.
   "call to unknown address" with an address in the heap: the game jumps into code from its
   data files (Motorhead: fonts, sprites). Replace the game functions that jump there with
   hooks and interpret the loaded code (LESSONS, Discovery).
2. Hangs: `--watch` → the last import call, and per thread its last one and what it
   waits for (handles and their state). Often a thread waiting for another one
   (see docs/LESSONS.md, "Threads").
3. Wrong result of a function: the difference test, or rebuild the function as a test snippet.
4. Graphics glitches: `--shot` with `{t}`, compare the pictures.
5. Look through docs/LESSONS.md. Many traps are already described there.
