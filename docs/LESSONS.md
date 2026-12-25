# Lessons

Traps found while porting Future Cop, Hogs of War, Gun Metal, Nuclear Strike and Black &
White. Most apply to any game of that time. Add new ones here.

## Threads

- Guest threads must take turns (`platform` turn lock), not run truly in parallel: games of
  the time assumed one CPU. Future Cop's async file reader and its callback share a one-slot
  mailbox and raced when run in parallel.
- Spin-waits: generated code checks `rt::POLL` at every loop head (target of a backward branch)
  and calls `rt_yield`, so a thread spinning on a flag lets the others run.
- But not at every loop head: a thread keeps the turn for a slice (0.5 ms, `SLICE`, timed with
  the TSC; Instant::now there cost 8%). Nuclear Strike's game thread and its input thread
  traded the turn 60 000 times a second, 15% of the game thread waiting.
- Imports give up the turn while they run. Glide's drawing calls never wait: they keep it
  (`Thunk::quick`, `SLOW_GLIDE` lists the ones that may wait), else hundreds of thousands of
  hand-overs a second.
- A message loop of PeekMessage and Sleep(0) must not spin: as `yield_now` Nuclear Strike's
  WinMain thread (priority LOWEST) took the turn ~340 000 times a second while the game
  thread was in host code, kept a core busy and made the game thread ~10% slower. The kit's
  Sleep(0) sleeps 1 ms when another guest thread runs or the caller is below normal priority
  (SetThreadPriority is kept per guest thread). Count turn takes per thread when the frame
  rate swings.
- A menu loop that runs its message pump and its frame without ever waiting keeps a core busy
  (Future Cop's 0x40bd00, PeekMessage only). Hook the pump and, when called from that loop and
  no message came, hand over the turn and sleep 1 ms (~1.0 -> ~0.1 core); input waits at most
  that long, menus animate by the time passed.
- The turn goes to waiters by priority (a higher one gets it at the holder's next loop head,
  as Windows preempts), else after the slice, then politely (behind all waiters: no
  starvation). SuspendThread stops a thread at its next loop head or before guest code after
  an import, never in host code (it would hold our locks).
- TerminateThread must end the thread, not be ignored: POD's shutdown kills its game thread
  (sleeping in a `Sleep(5000)` meant for that) and goes on. A thread still alive took a lock
  back and the shutdown hung now and then. It stops where a suspension would stop it, and in
  a wait it takes nothing (a semaphore taken there stayed with the dead thread); its mutexes
  are abandoned (WAIT_ABANDONED), its handle is signalled. Hangs that come only sometimes at
  closing: `--watch` shows each thread's last import and what it waits for.
- `hold_turn` (a picture drawn between logic frames, its static data put back after it) must
  hold through host waits too: the picture's buffer swap paced in `without_turn`, which gave
  the turn away. Motorhead 1.0's sound timer then ran inside the picture, the put-back
  restored its "mixing" lock as taken, and the game never mixed again (the race silent).
  `without_turn` keeps a held turn.
- Loop heads must not call into the host while nothing can change: with a lower thread
  waiting, `rt_yield` ran at every loop head (4.5 million calls a second, ~3% of the game
  thread). The holder clears `POLL` while its slice lasts or it holds the turn; waiters wait
  with a timeout of half a slice and set it again.
- The rest of such swings (phases of seconds, same work a frame) is where Windows puts the
  game thread: on a core's second hyperthread beside another process the recompiled code was
  ~35% slower; pinning it to one core helped (~375 -> ~425 fps) but cannot keep others off.
- Imports run without the turn, so `hold_turn` does not keep another thread's import out of a
  picture between frames. Pandemonium loads a level in a thread of its own while the map is
  drawn: what its ReadFile wrote into the heap during a picture was put back with the picture's
  changes, and about one start in ten crashed in the level's data. `hold_memory` from keeping
  the memory to putting it back; ReadFile, mmioRead and the heap take it too. A new thread's argument had
  the same fault (`guest_call` wrote it to the stack, which lies in the heap, before taking the
  turn). To prove such a race, slow the import down (a sleep between pieces of the read): the
  old build then failed nearly every time.

## x87

- The C runtime sets 53-bit precision, but renderers load their own control word (Future Cop,
  Nuclear Strike: 0xc7f, 24 bits, truncating). The generated code rounds 24 bits to nearest or
  truncating itself (`round24_between`, then `round24` with the error's sign from TwoSum/fma
  when the double lands on a 24-bit number or a middle); only other modes, subnormals and
  infinities call `rt_fpu_round` (it took 24% of Nuclear Strike's game thread). Results are
  often exact 24-bit numbers: without the error's sign that case went to the slow call.
  The usual cases cover them too: on a 24-bit number with no error (the error from fma/TwoSum
  only a branch's condition), and exact zeros (x * 0); in Nuclear Strike ~20 million
  operations a second had gone to the slow `round24`, its branch mispredicted. Keep the cut
  in a vector register (`vpaddq`/`vpand`): moving the result to an integer register and back
  put ~8 cycles on every operation of a chain.
- Cranelift makes a pure value where it is first used: values made once for a run (the
  rounding mode's tests) were made again in every operation's block, as those do not
  dominate each other. Now the control word and its tests are Cranelift variables
  (`Lifter::set_fcw`), made where the control word changes (function start, after calls,
  fldcw): branchy x87 code (Recoil 0x487f90) no longer loads and tests it at every join
  (~1.5 %).
- Alias regions in Cranelift's memory flags (`Cpu` state and guest memory apart) gave
  nothing measurable, and one access tagged with the wrong region breaks the game silently
  (test `alias.rs`). Keeping x87 registers across jumps (shapes per target, fix-ups on
  edges) was correct but no faster than the control word's variables alone. Motorhead
  measured the same (2.18 against 2.28 ms a picture, within the noise of two runs).
- Overlapping instructions (Watcom's `test ax, 0xcf89` whose last two bytes are a `mov` that
  a branch jumps to): two instructions fall through to the same one, which is no branch
  target. It has to count as a join, else what one way cached is used on the other.
- A switch read at lifting time (`NO_NEAR24`, ...) is not part of the compiled code's cache
  key: delete the cache file between A/B runs, else the second loads the first's code.
- Under 0xc7f a straight run with 4 or more x87 operations is lifted twice (`rz_runs`,
  `versions`): if the control word truncates to 24 bits, `rt_mxcsr_rz` sets the SSE rounding
  to truncate as well, and each operation is the double one cut to 24 bits (truncating twice
  is truncating once), tested only for a normal result (`arith_rz`); a float store is a
  plain fdemote. Nuclear Strike's projection routines: 16.6% -> 7.1% of the game thread.
  Traps: Cranelift moves and shares pure float operations, so write the cache back before
  the switch (nothing computed under the old rounding reaches the run) and let each result
  feed a branch (made after the switch); our own Rust helpers (`rt_fpu_round`) must set the
  default rounding themselves; keep out what the SSE rounding would change wrongly (fild
  qword's conversion) and what changes the control word (fldcw, helpers).
- The reference had two wrong answers the versioned code showed: a float store beyond a
  float's range under truncation gives the largest float (masked overflow), not infinity;
  and a truncated double overflow gives the largest double, which must go to the slow path.
- `tests/x87_bench.rs` (`--ignored --nocapture`) times a projection-like loop under 0xc7f
  and 0x27f: a steady number, unlike a game's frame rate.
- The register stack lives in Cranelift values along straight runs of instructions
  (`x87::Cache`), with the control word and its rounding tests; it is written back before
  branch targets, calls, helpers and anything not a plain integer instruction (renderers'
  projection loops are long fld/fmul/fxch/faddp chains). `tests/x87_cache.rs` compares random
  chains cached and uncached (`lift::X87_CACHE`).
- A function can run on into the next one without a jump (Expendable 0x44d690: a
  stack-argument entry loads a float with `fld` and falls into the register-argument function
  at 0x44d6a0, which takes it from ST(0)). The cache was written back only before joins
  inside the function: the value was lost, and a depth index of -2e7 crashed. It is written
  back before running on past the function's end as well (test `x87_fall`).
- `fild qword` / `fistp qword` is the compilers' 64-bit memcpy idiom: an exact integer shadow
  (`st_int`) keeps it bit-exact.

## CPU

- CPUID: report family 5 and MMX (a Pentium MMX). At first the kit lifted only movd/movq
  and hid MMX, so every game and library (Bink, Smacker, Miles, QMixer, D3DX) ran its plain
  x87 or integer path while the speed work went into making that x87 path faster. Wrong
  order: the faster paths the game asks for come first (GUIDE 8a, rule 3). All of MMX is
  lifted now (`lift/mmx.rs`). SSE is not yet: report it once its float instructions, mxcsr
  and fxsave are lifted. Look with `rtools simd` (Recoil: 410 MMX instructions in 10
  functions; Bink 323, Smacker 175).
- MMX on the host: an MMX register is the low half of a 128-bit vector; shifts by the lane
  width or more clear the lanes (psra: fill with the sign), where the host's vector shifts
  take the count modulo the width; pmaddwd is Cranelift's `iadd_pairwise` of the widened
  products (lowered to one pmaddwd); packs and unpacks work on [dst, src] in one vector.
- Keep AC and ID through pushfd/popfd: the CPUID presence test flips ID.
- `in` from the gameport reads 0xff (nothing connected); `out` does nothing.
- Flag liveness: an instruction that may leave the flags alone counts as reading them too: shifts by
  0, and `repe cmps`/`repne scas` with ecx 0 (`xor eax, eax; repe cmpsb; je`). Missing the second
  one crashed Black & White: Creature Isle on entering its world. To find such a fault:
  `FLAGS_ALL` (all flags computed), then a test in `flags_live.rs`.

## Speed

- State a game sets before almost every primitive must be a vertex attribute, not a uniform
  that ends the batch: Test Drive 4 calls grDepthBiasLevel before nearly every triangle
  (~700 000 calls in 2 s), a third of the game thread as a uniform; as a vertex attribute
  124 -> 272 fps (the alpha test the same, Nuclear Strike).
- With these old games the GPU is never the limit: a few thousand triangles a picture take a
  modern GPU a fraction of a millisecond. A low frame rate is on the CPU side (translated game
  code, our per-call cost, draw calls and state changes, uploads, the turn, the driver's
  SwapBuffers / glFlush / synchronisation). Never blame the GPU, never cut shaders or
  resolution first: measure and find the CPU cost.
- Measure before guessing: `--sample` samples the thread that swaps Glide's buffers
  (recompiled function, or host module unwound to our own frame), `--sample-raw=<file>`
  all samples; symbolise our own addresses with a build with
  `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only` and llvm-symbolizer. `--dump=<hex>`
  disassembles one function's compiled code; with both set the sampler counts that
  function's samples by offset in its machine code (the dump's offsets). Hooked functions
  count by their lifted originals (`Dispatch::hooks`): left out, they counted for whatever
  function lay before them in memory (Future Cop: a 3-instruction function at 21%).
- The frame rate varies by ~10% from run to run (the same scene, the same build): a gain of a
  few percent does not show in fps. Time the code itself (a timer around the path, both
  variants in one build behind a switch, alternating runs). The player's key (`Game::fps_key`,
  default F12; setting `ShowFps`) or `--stats` shows frames a second and frame times
  in the window (no RivaTuner hooking our GL).
- The Linux start window is its own process (`<exe> --splash`) without a game folder, but it
  draws with the game's GL code: anything there that reads a setting (the registry lies in the
  game folder) panicked with "game folder not set" (rustcoil v0.1.1). Settings give their
  default where no game folder is known (`has_game_dir`).
- EGL and GLX let a window's surface be current in one thread at a time (WGL does not mind):
  the present thread's shared context failed with EGL_BAD_ACCESS and died, the game waited for
  it forever (black window before the first video; rustcoil v0.1.2, the same in motorhead_rust).
  Off Windows a context holds the surface only while it draws into the window (under PAINT)
  and is current surfaceless otherwise (`gl.rs`: take_surface, release_surface).
  A context first made current surfaceless has GL_NONE as its draw and read buffer and keeps
  it once it gets the window: the present thread drew nothing, the window kept the last
  picture the window's thread drew (Expendable's issue #2: the loading picture over the
  running level, Linux only, every setting). `Shared::present` sets BACK after take_surface.
- Count before optimising a path: a temporary counter in the slow call (`rt_fpu_round`, the
  Glide flush's reasons) told what a profile could not (which operations, which state change).
- A Glide renderer drew ~250 batches a picture because the game changed the alpha test
  (grAlphaTestFunction / ReferenceValue) between almost all primitives: state a game changes
  per primitive belongs in the vertex data, not in uniforms that end a batch (the driver's
  draw calls were ~10% of the game thread). A mapped ring buffer and cached uniforms gained
  ~3% beside it. (The kit's Glide has no alpha test yet: add it that way.)
- NVIDIA's glGetUniformLocation makes system calls: ~10% of a game thread at a few lookups a
  frame. Ask once (`gl::uniform`).
- Indirect calls (function pointers, Glide through GetProcAddress) look the target up:
  `rt_lookup` reads a dense table, thunks miss at once; a binary search there cost 7%.
- The guest memory's base as a register: large functions (~50 KB of machine code) spilled it
  and reloaded it from the stack at nearly every access. Reserved at `rt::FIXED_BASE`
  (0x7fff0000, below 2 GB) it is a constant folded into each access's displacement (+11%).
  Reserve it first thing (`run`), before other allocations take the place. Future Cop, without
  such large functions, still gained ~5% (with the hook index in the stub).
- Per-call costs at ~2 million hooked calls and ~400 000 imports a second: a binary search
  for the hook (now its index in the stub), the thunk table's lock (now a copy per thread),
  an `Arc` clone of the thread's record at every loop head, the thread id from the system,
  four SipHash maps per primitive. Each was 1-4%.
- A game downloads the same texture rows again and again (Nuclear Strike marks a page's rows
  dirty, its picture restore marks them again: ~30 000 single-row uploads a second, 87%
  unchanged): compare with the kept raw texels and skip; upload the rest together.
- A picture between logic frames saving and restoring 625 KB of static data: a fresh `Vec`
  each time came from the system (page faults); keep one, and copy only the pages written
  (`MEM_WRITE_WATCH`, `Memory::written`).
- SwapBuffers costs 0.4 to 0.7 ms of the calling thread in the driver, also with nothing
  else to do: show pictures from a present thread of one's own (`window::present_later`;
  Nuclear Strike ~202 -> ~243 fps). The game may draw on into its buffer at once (and some
  draw only what changes): the present thread gets a GPU copy, two copies take turns, and
  fences both ways keep the GPU from reading a copy being made or overwriting one not yet
  drawn. Not a gain everywhere: Future Cop (~650 fps, one GPU copy a picture) was slower with
  it (692 -> 638); measure per game, `--present=0` turns it off.
- NVIDIA's "Vulkan/OpenGL present method: prefer layered on DXGI swapchain" (driver setting)
  made a windowed OpenGL game slower, not faster: Future Cop 792 -> 517 fps, its thread waiting
  ~39% in SwapBuffers instead of ~14%. Leave it on Auto.
- Hot game functions rewritten in Rust (projections, polygon set-ups) gained 6-20% each.
  Kept exact (same operations, order and rounding) and checked by a switch that runs both:
  not one difference in millions of calls. Future Cop's Glide display list walker (~1000
  instructions, ~25% of its game thread) in Rust: ~490 -> ~645 fps; its locals kept in the
  game's stack frame, so even the values the game leaves unset come out the same, and the
  check compares the Glide calls of both (traced, ours not done). Its terrain pass (projection,
  culling, display list records; ~6% of the game thread) was integer code only: exact by
  following the instructions, checked by comparing the outputs (the vertex buffer, the records
  appended, byte for byte), ~675 -> ~729 fps. Port a hooked callee inside its caller: the
  hook's round trip per call (thousands a picture) goes too.
- Before porting the kit's x87 work (rounding inline, register cache), look for `rt_fpu_round`
  in the profile: in Future Cop it was not among the top 25, the work was not worth it.
- Each framebuffer switch cost NVIDIA's driver ~7 µs of the calling thread. A bloom chain with a
  framebuffer per level (14 switches a picture): one framebuffer, the levels attached in turn,
  ~135 -> ~114 µs a picture. Lifting longer x87 runs under 0xc7f (over
  branches) gained nothing: the renderers' cost was their size, not the rounding.
- Upload each batch's vertices with glBufferSubData, not by mapping the buffer's range: every
  map made NVIDIA's driver thread catch up first (Future Cop with its effects on: 23-31% of the
  frame; 354 -> ~555 fps together with the next two points).
- No set lookups inside a sort's comparison: Future Cop's walker sorted the display list by
  "is terrain" / "is cast-only" with a std HashSet looked up in every comparison (~15% of the
  frame). Look each record's key up once, then one stable sort by it; sets of guest addresses
  take a fast hash (Fibonacci / multiply-shift), not SipHash.
- Ask the driver nothing per picture: a blit's uniform locations asked every picture waited for
  the driver too (even a few calls). Cache them (`gl::uniform`).

## Windows

- Implement all of the EXE's own imports early, not only those the game stops at: rare ones
  are called late (Recoil sorted files with CompareFileTime only at the end of its first
  level, ~25 minutes in). Imports of guest DLLs loaded with it (MFC, MSVCRT) mostly stay unused.
- VirtualAlloc hands out 64 KB aligned blocks (Windows' allocation granularity): games' own
  heaps may rely on it (Nuclear Strike's SSMemAllocAlign corrupted its free list at 4 KB).
- A game may draw from more than one thread (Nuclear Strike's text before a mission): GL
  objects that contexts do not share (vertex arrays, framebuffers) are made per thread, and
  a thread's GL work must be flushed before another context uses it (only while two draw:
  flushing every call cost ~7%). The window's thread may be busy running the game: it makes
  a shared context ahead, so a thread drawing first does not wait for it.
- Answer as Windows 95/98 did, not as NT does, where a game tells cases apart by the error:
  Ultim@te Race Pro takes any LoadLibraryA error other than 1157 (ERROR_DLL_NOT_FOUND) for
  "the PowerVR driver is there but broken" and stops with a message box.
- A surface asked for with a pixel format gets that format, also when it differs from the
  display's (24-bit system-memory surfaces for TGA pictures under a 16-bit display): the
  game reads the format back and fails when it is not what it asked for.
- Glide games may add the SDK's "snap" (3 * 2^18) to screen x and y so that the float's low
  bits are the hardware's fixed point; the hardware ignores the rest. Take it off before
  drawing (`glide.rs` `unsnap`), else every polygon lies far off screen and only the
  clear colour shows.
- A game's own error handler is worth a hook early: it often gets the message text (Ultim@te
  Race: 0x494040, text in ecx) where the message box shows only "Direct X error".
- PlayStation ports may divide by zero on purpose-free paths (a depth of exactly 0): the
  PlayStation does not trap. `Game::div_by_zero_goes_on` divides by 1 and logs once.

- WM_PAINT: windows need a dirty flag; GetMessage/PeekMessage return WM_PAINT when the queue is
  empty. Menus that are redrawn only at WM_PAINT stay stale without it.
- Never send WM_ACTIVATEAPP 0: games pause themselves on it. Release held keys when the focus
  goes instead.
- Exit with TerminateProcess (`_exit` on Linux) after saving the registry: with audio, gamepad
  and GL threads killed mid-way a driver could hang in the DLLs' clean-up.
- Before that TerminateProcess (Windows) delete every OpenGL context, each on its own thread after
  glFinish, and let those threads end: NVIDIA's driver destroys a deleted context's GPU side only
  when its thread ends. A process ended with them open leaves hardware queues in use to Windows
  (POD's issue #14: a blue screen on exit, 0x119 with 0x3000, `VidSchTerminateHwQueue`, with GPU
  scheduling on). `window::close_gl`, `kernel32::end_thread`. A thread ended by TerminateThread
  must notice it in a long Sleep too. To check: cdb with breakpoints on win32u's
  `NtGdiDdDDICreateContextVirtual`/`DestroyContext` and ntdll's `NtTerminateProcess`: as many
  destroyed as made before the end.
- ShowCursor keeps a counter; while hidden and focused, grab the cursor (confined, else locked).
- COM QueryInterface adds a reference: Motorhead queries IDirectDrawSurface for a newer
  interface and releases the first one; without the reference its flip chain was gone
  ("create backbuffer(s) failed").
- RAD's Smacker (SMACKW32.DLL): compile the game's own DLL with the EXE (`Game::dlls`,
  rebased out of our heap at 0x10000000) instead of writing a decoder. It draws each frame
  with GetDC on a DirectDraw surface and StretchDIBits (GetDC of a surface is the surface,
  `ddraw::surface_of_dc`); its sound goes through waveOut (`waveout.rs`: CALLBACK_NULL, it polls WHDR_DONE, so a
  header is marked done by a host thread when the mixer has played it).
- 8-bit display modes must be offered: Motorhead's menu wants 640x480 or 640x400 at 8 bits
  and quits without them.
- DDBLTFX: dwFillColor is at 0x50 (an earlier port read 0x48 and drew black).
- DirectDraw windowed: the primary surface is the whole desktop; show the window's rectangle.
  Show blits to the primary at the next message poll, a Flip, or 50 ms after the first unshown
  change: showing every blit makes menus flicker while they build up.
- Keyboard hooks (WH_KEYBOARD) get only the four key messages, not WM_CHAR.
- A game may take one message a frame (Pandemonium's 0x436e20: one PeekMessage/GetMessage
  round). A held key's auto-repeat then piles up (WM_KEYDOWN and WM_CHAR per repeat) and the
  key stays held after its release, the longer the longer it was held. As Windows does, a
  repeat folds into the pending WM_KEYDOWN's repeat count (`fold_repeat`) and only one
  WM_MOUSEMOVE waits at the end of the queue (`push_move`).
- Such a game sees a key a logic frame late when it takes the message after its logic, and
  later still behind another key's messages. Take the keys before the logic frame
  (`keys_frame`, `key_due`): ~50 ms sooner in Pandemonium. A key's second change must wait for
  the next frame, or a short tap goes down and up unseen. `key_due` leaves Escape to the
  game's own round (its pause); a game with another pause key needs that key there.
- Gamepad triggers do not all rest at 0: a "HID-compliant game controller" through gilrs rests
  at ~0.45, and a fixed threshold (0.3) fired the heavy weapon all the time. Note each pad's
  lowest trigger value seen (the first read to start with) and count 30% of the travel beyond
  that rest as pressed (`dinput.rs` `trigger_down`, from future_rust_cop).
- Windows offers a PlayStation 5 DualSense (and Edge) only as a raw controller, not through
  Windows.Gaming.Input: gilrs did not recognise it. Read it over HID instead (`dualsense.rs`,
  hidapi's pure-Rust backend, from future_rust_cop, confirmed working by a player): USB report
  0x01, Bluetooth 0x31 after reading feature report 0x05; gilrs' view of such a pad is left out
  while HID reads one. Linux's hid-playstation driver gives gilrs a normal pad.
- Only the window's thread may pump (`window::pump`, `dinput::ensure_polled`): joyGetDevCapsA
  pumped from POD's game thread, and from then on the window showed nothing new and took no
  input (the game ran on behind it). Off the window's thread use what the last pump read.
- DirectInput gets input without the game's message loop: a game may wait for a key with
  Sleep and GetDeviceData only (Recoil's briefing). DirectInput reads fetch the window's input
  (`user32::poll_input`), else such a wait never ends.
- A game that draws its own cursor in its menus (it hides the system's and reads where the
  mouse is): never catch the hidden cursor there. winit keeps a caught hidden cursor in the
  window's centre on Windows, so only raw motion arrives and the menu cursor stands still. The
  game's hook says which mode it is in (`window::cursor_drawn`); in missions it is caught.
- Never delete the player's files. The setup's cleanup ("what the game does not need") put a
  game's files and its CD image into the recycle bin because `Identity` did not list them all;
  it is gone. DeleteFileA deletes only inside the game folder (host_path falls back to the
  parent, the CD's top folder, for reads), and nothing is written outside it. Test runs pass
  the EXE's path; a start without it runs the setup.
- Scripted runs (`--input`) never catch the cursor: the window takes the focus and would
  lock the mouse of whoever sits at the computer while the script runs.
- Glide textures: s and t go 0..256 over the longer side for every texture size (scale by
  size / 256); a tmu's oow counts only after grHints(GR_HINT_STWHINT, W_DIFF_TMU0): take the
  vertex's (POD leaves garbage in the tmu's: HUD panels one texel, the track vanishing in
  curves), the tmu's only when the vertex's is 0 (Recoil), also for the texture rectangle; small
  textures repeat over a primitive (wrap inside the texture, its layer is larger). A game may
  download hundreds of small textures at once (Recoil 621 at a mission's start): the layer
  array grows. Never glGenerateMipmap a large array per download: hundreds of them at a
  mission's start took the NVIDIA driver down ("Unable to recover from a kernel exception",
  exit 0xC0000409, in the Application event log); mipmaps per texture on the CPU.
- The Voodoo's TMU memory outlives grSstWinClose / grSstWinOpen: POD downloads its cars'
  textures, opens the screen again and draws with them (white cars while the textures went
  with the old screen). A texture source with no texture downloaded there: log grTexSource's
  addresses against the downloads.
- Everything packed into a vertex for the shader needs bits for its largest value: the layer
  had 8 bits, and once the array grew past 256 layers the textures loaded last (Recoil's
  vehicles) read a wrong layer and came out black. Glide's clamp stops at the texture's edge,
  not only at the primitive's texture rectangle.
- Find what draws a wrong pixel with false colours: give every draw state its own constant
  colour (logged with its state) and look at the screenshot; then log the primitives covering
  that pixel (mind grSstOrigin: y from the bottom).
- Glide draws at the window's resolution, so a mouse position in the shown picture's pixels
  is not in the game's (Recoil: 1280x960 against 640x480). grSstWinOpen calls
  `window::set_screen`: input positions are then in the game's screen pixels.
- Games that move their own cursor by DirectInput's mouse motion (times a sensitivity: Recoil
  ~1.2) drift away from the system pointer in a window. Hook the cursor update: in the menus
  put the cursor where the pointer is (`user32::mouse_pos`) and keep the motion for the game.
- Videos drawn as textures (Recoil's menu) that cannot be opened (no decoder) may have zero
  frames, and the game's `time * rate % frames` divides by zero: leave such textures out.
- MFC 4.2 games: load the game's own MFC42 / MSVCRT / MSVCP50 as guest DLLs and compile them
  with the EXE (`Game::dlls`, `platform/module.rs`) instead of writing MFC in Rust. MFC
  subclasses windows in a WH_CBT hook called inside CreateWindowExA before WM_NCCREATE.
- MCI CD audio with MCI_NOTIFY: post MM_MCINOTIFY (wParam 1, lParam the device) when the play
  ends. Games that loop their music one track at a time wait for it (Recoil) and fall silent
  after one piece without it (`cdaudio::poll` from the message loop).
- Input fetched inside a DirectInput read goes to that read: a game that reads one keyboard
  device in two places in turn (Recoil: one returns a pressed key to skip a video, one fills
  its key table) lost about every second press. Fetch input in the message loop; a DirectInput
  read fetches only when the loop has not run for 20 ms (`user32::poll_input`).
- DirectInput's SetEventNotification: set the event at every new input of the device. POD's
  message loop waits for it in MsgWaitForMultipleObjects and only then reads the keyboard
  (GetDeviceData): without it, Escape (pause menu) and menu keys did nothing.
- A game may check that a codec is installed before it plays a video: POD reads SYSTEM.INI
  [Drivers32] VIDC.IV41 and looks for ir41_32.dll in the system folder (FindFirstFileA),
  else shows a "no Indeo" picture for 10 s and no videos. kernel32 answers both for the
  codecs `avi.rs` decodes (`avi::codec_driver`, `avi::is_codec_dll`).
- AVIStreamGetFrame with no wanted format: a packed DIB (header, then 24-bit pixels bottom row
  first); inter frames need every frame before, so a getter decodes from the last frame it
  gave (back: from the start). Video sound may come as MS ADPCM straight to waveOut (POD,
  CALLBACK_WINDOW, polling WHDR_DONE): Windows' ACM decodes it there, we do in `adpcm.rs`.
  Check decoders against FFmpeg (the `indeo` and `adpcm_like_ffmpeg` tests): bit-exact.
  But FFmpeg is not always right: its Indeo 4 shows B-frame groups in stream order (I+P1 B B
  P2 B B ... shown I B B P2 B B ... P1), so POD's intro jumped back and forth every third
  frame after ~49 s while matching FFmpeg exactly. Also look for jumps between pictures (a
  frame much further from both neighbours than they are from each other).
- Messages posted to a thread (PostThreadMessageA, waveOut's CALLBACK_THREAD) go only to that
  thread, the windows' messages only to the thread that made the first window: POD's sound
  thread waits in GetMessageA for MM_WOM_DONE and must not take the game's input.
- A thread other than the window's must really wait in GetMessageA (a condvar signalled by
  posting), and pump nothing: POD's sound thread spun there, holding the mixer's lock against
  the audio callback, and waited for the CD's lock while MCI_PLAY read a whole track (read
  without locks held). The stream logs "audio stream gap" when its writer was too late.
- Semaphores first come first served, as Windows hands a released count to a waiting thread:
  a thread that released and at once waited again kept it (POD's render lock: its sound
  thread waited up to 90 ms, gaps in the sound).
- .ini files (GetPrivateProfileStringA and the rest): a bare name is in the Windows folder
  (GetWindowsDirectoryA, below the game folder); writing only inside the game folder. A path
  in the installed game's folder (an .ini's "Directory=") is the game folder (`host_path`).

- C++ exceptions are part of a game's normal flow, not only its end: Granny throws its error
  class when a scene has no animation part, a `catch (...)` logs and throws again, the caller
  catches and goes on. Ending the run at RaiseException never reached a picture. How a catch
  gets back into recompiled code without unwinding the host's stack: the catch block is run
  from the import (below everything on the guest stack, as Windows does), then `Cpu::stop =
  STOP_CATCH` makes each recompiled frame return, and the first caller above the catching
  frame calls the address the catch block returned and goes on as after its call
  (`rt::rt_catch`, `tests/catch.rs`). A function with an exception registration (any `fs:`
  access) is never inlined: its frame must be its own. Handlers that are not C++'s
  (`__try`/`__except`) are passed over, not run.
- `CreateMutexA` clears the last error: a game that asks "do I run already" reads
  GetLastError after it (ERROR_ALREADY_EXISTS) and found an earlier call's error.
- A screen of 256 colours is asked for by `GetDeviceCaps(SIZEPALETTE)`; a game made for one
  ends when the answer is the desktop's 0.
- `GetWindowPlacement` before each wait for the vertical blank (a game that does not draw
  while minimized): it must be there, a stub's zeros read as "hidden".

- Registry value names may end in a space: Pandemonium 2 saves its games as "Game1 ".
  `registry.txt` cut it off when loading, so the saved games were gone after a restart (not
  within the run: test saving across a restart). It is written when the game closes a key it
  changed, not only at the end: a killed run keeps them.

## Discovery

- MSVC puts jump tables right after `_exit` calls: decoding must stop at a table's bytes.
- Code addresses stored in data (function pointer tables, a renderer's jump targets) must be
  entry points too.
- Other code jumps into the middle of functions: those places become extra entries.
- A word of data can point at the last bytes of a real instruction (a backward jne's ff),
  which then decode as `call far [edi+5Eh]`: taken as a function, it pushes out the real
  function around it, and a callback known only from `mov edx, imm` became "call to unknown
  address" (Recoil's save game, 0x41f6f0). Far calls and jumps through memory count as not
  compiled code (`plausible`).
- Watcom EXEs (Nuclear Strike, Motorhead): every section's virtual size is 0 (the raw size
  is the size), the .bss has a raw size but no raw data (offset 0: zeros, not the file's
  first bytes), and the start-up tables have 6-byte entries (data scanned at 2-byte steps in
  DGROUP). Without the size fix `find_functions` found 55 of Motorhead's ~2200 functions.
  Watcom writes cs:, es: and ds: prefixes that MSVC code does not: they are no sign of data.
- A candidate found as a number must start like a function (push, mov, sub, ...): a data
  word into the middle of an instruction (Motorhead 0x433764: scasb, push, add bh,bh) blocked
  a real callback known only from `push offset`, whose code ran over it (`plausible`).
- An EXE with relocations names every pointer: use them. Ignition's .data holds the text
  "...AME", which read as the word 0x454d41 points into the middle of an instruction and made
  a function there (the real function around it was cut and crashed). Only words .reloc names
  count when an image has relocations (`Image::relocated`).
- Hand-written assembly can sit in a section flagged as data (Ignition: a decoder in .data
  with its jump table behind it, and a writable section `code` with the software renderer).
  Discovery skips it and calls into it end as "call to unknown address": give the ranges as
  `Game::code_in_data`.
- Some games keep **code in their data files** and jump into it after loading (Motorhead's
  fonts and sprites: a run of `mov [eax+d], imm` per glyph or row). It is not compiled:
  "call to unknown address" in the heap. Replace the game functions that jump there (they
  are few) and run the loaded code in a small interpreter (motorhead_rust `loaded.rs`), as
  long as it is that simple.
- Watcom's runtime uses `call next; <table>; next: pop edi; ret` for a table's address: the
  bytes after the call are data and decode as garbage. Hook the function (edi = the table).
- Watcom (POD): a function's jump table lies in front of its code (`past_own_table`); the
  linker keeps unused library functions nothing calls (taken from where the code before
  them ends, past the filler, `gap_starts`); functions share tails that are called on their
  own (an operand naming an instruction start becomes an entry); operands go before data
  words (surer). `ret n` with n not a multiple of 4 marks data decoded as code.
- Self-modifying code is not only `mov [code], x`: Test Drive 4 stores its near plane with
  `fstp dword [code]` into the immediate of `cmp edx, 77665544h` (its placeholder) that
  decides whether a track vertex is divided by its depth. Missed, the placeholder stayed:
  nothing far was divided, the whole landscape and sky landed far above the screen and the
  picture looked like a camera pointing at the ground. `Smc::find` takes x87 stores (fst,
  fstp, fist, fistp) too. A placeholder like 0x77665544 or 0x12345678 in an operand is the
  sign: `rtools smc` must list it.
- A function's address points past the filler in front of it, never at it: a word in POD's
  MMX build's DGROUP (0x440003) pointed at `lea eax,[eax]` and zeros, was taken as a function
  and pushed out the real code around it ("call to unknown address" 0x43fb30). A candidate
  found as a number may not start with Watcom's filler (`plausible`; `mov edi,edi` stays,
  MSVC's hot-patch start).

## Game logic and frame rate

- A game with fixed logic steps and interpolated pictures can still move something per
  picture by a step made for one per logic step. Test Drive 4's start fly-around pulls the
  camera in by 55 a call (3800 to 1600 in 40 logic steps); called once a picture, at 60 fps
  the distance went to almost nothing and the chase camera stayed above the car. Since the
  frame rate varied between runs it came and went ("2 of 8 runs"): when a fault depends on
  the run, suspect the number of pictures in a stretch of logic time. Scale such moves by the
  logic time since the last picture (rust_drive_4 `camera.rs`).
- grBufferSwap(1) waits for a retrace: a game that swaps so never drew more pictures than
  its refresh (Test Drive 4: 60 Hz from grSstWinOpen). Pace it at that rate
  (`frame_limit::pace` with that period, from `GlideExt::before_shown`) until its per-picture
  steps are known.
- A main loop that runs a pass of the game whenever no message waits keeps a core busy on
  title screens and menus (Test Drive 4: ~47 000 passes a second); start a pass at most once
  a millisecond. Polling waits on grSstVRetraceOn: hook the game's thunk and sleep where the
  wait asks for the next retrace's start (by return address; the wait for its end must get
  the honest state, or it never ends).
- A game that swaps without waiting (grBufferSwap(0)) and measures its time step may still
  clamp the step from below (POD: at least 10.8 ms, ~93 fps): far above that rate the game ran
  several times too fast (race clock, cars). Look for such clamps where the clock is read and
  hook that function to give the real time since the last frame: POD's race runs in real time
  at any rate (`frame_time_step` in rust_pod_gold's hooks.rs). Keep the step in the clock's own
  unit (POD: whole milliseconds from timeGetTime, times 65) and carry the rest to the next
  frame; never give a step of 0: the same function is called thousands of times a second in
  a wait loop (POD's logo video), which with steps of 0 never ends. With a smallest step,
  cap the pictures at that rate (`frame_limit::pace`'s `shortest`: 1 ms for POD), or the
  game runs fast again. Owe at most one smallest step, or the wait loop's debt slows the
  frames after it.
- Never shorten a game's logic frame to raise the frame rate: logic written as
  `(rate * ticks) >> 8` breaks (hits, effects, hovering). Draw extra pictures between logic
  frames with interpolated positions instead (`platform::tween`, Future Cop's `fps.rs`,
  Nuclear Strike's `pictures.rs`; GUIDE.md 8b).
- Rounding the game's time to whole frames is not enough: code that counts frames (a trail
  piece a frame) still runs per picture, and deadlines set with one time and compared with
  another break. Fix the loop's rate; give pictures only drawing.
- Logic may assume a frame longer than the fixed one: `dt / 0x114` (1/55.6 s) with the rest
  dropped is 0 at 60 frames of 256: carry the rest (Nuclear Strike's autopilot).
- Pictures: interpolate a frame late, only while drawing; quaternions for rotations; put back
  static data (not a memory manager's lists), hold the turn meanwhile; draw from the data a
  double-buffered renderer had before the frame's own drawing.
- Shaking only in turns, with interpolation working: the game's camera may be built from
  whole angle units (1/4096 turn) cut from finer ones it keeps (16.16), so it turns unevenly
  per frame and, orbiting the player at a distance, its place jumps. Log camera and player
  per logic frame: uneven camera steps with smooth player steps mean the logic. For the
  pictures only: note the point followed (camera less its offset, computed with the game's
  own matrix: one's own rounding times the distance is noise again), interpolate the fine
  angles, build the matrix in floats (checked against the game's), place the camera from
  that point (Nuclear Strike's `pictures.rs` `cam_update`/`view`).
- A pause of one's own (an overlay menu stopping a fixed-rate logic clock) must leave that
  clock even with the game's real clock afterwards: the game reads both. Nuclear Strike's
  Esc menu set the mission start from the real clock on resuming (`strikeClockPause_`); with
  the logic clock lagging by the pause the mission time went back, a negative time step ran
  `Slerp_` some 4 billion times and the game froze. Do as the game's own pause: move the
  logic clock up to the real one (whole game ticks) and the start times the game subtracts
  (mission start, last tick) by the pause (nuclear_rust_strike's `frames.rs`
  `logic_frame_us`). Test: own menu open and closed, then the game's pause menu.
- A PlayStation port may divide by zero where the PlayStation did not trap (a point at the
  camera's depth): report it once and divide by 1 rather than stop (nuclear_rust_strike's
  `lift.rs` `div` and its event handler; the kit's lifter still stops).
- Generated code must not hold host addresses as constants if it is cached: statics move from
  run to run.
- A logic frame found late (a picture or a sleep ran past its start) must not become a longer
  frame: Future Cop's frame wait took the 9 ticks it found as frame time and game time, but
  its logic moves player and camera as far in every frame, so things went slower for that
  frame (~1% of frames, a stutter every few seconds). Return the due tick for frames 1...7 ticks
  late; the next frames catch up. Leave larger delays (a whole frame or more) to the game.
- Keep the pictures' own schedule across logic frames: started again at each frame, only whole
  pictures fit into a frame (60 fps gave 75, 100 gave 112.5 at 37.5 logic frames). The frame's
  own picture counts as one of the rate's and waits for its slot (else at 100 fps pictures came
  1, 5, 3, 3, 2, 4 ticks apart); the schedule runs at most 2 periods ahead, since the game's
  clock goes back after a pause and starts again with each level.
- Log a line per picture shown with the game time it shows, not only its frame time: uneven
  steps of the shown time stutter even when every picture comes on time (future_rust_cop
  `framelog.rs`, `examples/framelog.rs`, `tools/framegraph.html`, which also reads CapFrameX
  captures). Count a hitch at 1.5 times the median and 4 ms over it (1.5 times alone counts
  noise at high rates).

- `--shot` takes at most a picture each 500 ms: a picture held after a burst of presents
  (title screens: a few clearing flips, then the image for seconds) was never shot, and the
  start looked black. A held picture is now shot when the interval has passed (the window's
  thread at its next pump, the present thread after waiting that long).
- A flaw that screenshots do not show is in the timing: a single picture is right, a series
  is not. Measure what the drawing used, not what we set: after each picture's drawing (before
  putting values back) read the object's world matrix and the camera matrix the drawing made,
  and plot the object's place in camera space over the shown time. Recoil's tank, smooth in
  our own values, stood still in the pictures between logic frames and jumped in each logic
  frame's: the drawing drew from world values the logic writes (a root object) or only the
  logic frame's drawing makes (a child, made from its parent's for nodes marked changed).
- Interpolate a root's world values with its own (only where they are equal: exhaust trails,
  roots whose world values the logic sets apart, were stretched across the picture) and make
  the children's by the drawing's rule (check against its result); after the picture make
  them from the newest values. Writing back world values noted at the logic frame put back a
  child's a frame old: objects and pictures drifted apart. Marking nodes changed in a picture
  made the drawing remake only their bounding spheres (a test that moved the object then hid
  it by culling, which looked like success). Leave children whose world values the logic
  moves (effects): they do not fit the rule, or the logic changed them (compare right before
  and after the logic call).
- Putting the real places back after a picture must skip what the game itself wrote while
  drawing: Future Cop's render block holds logic that moves a robot into a teleporter's target;
  writing the noted place back undid the teleport at high frame rates. Compare each place with
  the value written for the picture and put back only those still equal.
- A logic frame's own picture drawn after a swap less than a period before the frame was due
  showed the game earlier than `alpha` can (cut to 0): steps alternated (1.80 and 1.54 degrees
  at 120 Hz). Draw pictures until one is shown at the due time (`LogicClock::frame`).
- A game remembers what it set Glide to and skips calls that change nothing. Putting its data
  back after a picture between frames puts these notes back, but not Glide: they disagree as
  soon as two pictures end differently. Pandemonium 2 had one picture with a black sky each
  time its HUD had slid out. Look for a compare with a variable before grColorCombineFunction,
  grChromakeyMode and the like, and put those variables in `Statics.left`.
- Such a single wrong picture hardly shows by looking: take every picture
  (`--shot-every=25 --shot-from=...`) and count its black pixels.
- A move that "cannot be timed" with pictures between frames may be the delay, not the logic:
  Pandemonium's double jump is taken for 6 logic frames, the last two after the top, and the
  top was fully on the screen 41 ms after its logic frame ran. Log per logic frame the pad
  bits, the value the game tests and the time, and the times of the pictures; then press at
  every frame around the window (`--input`) before and after the change.

## Widescreen

- Look for a separate x scale of the projection before hooking every projection: Nuclear
  Strike's `View_SetWindow_` makes x and y scales from the view window and every projection
  (fixed point and x87 assembly) reads them. Narrowing that one value by (4/3)/aspect (and
  what the game derives from it: clip margin and bound) was the whole Hor+ projection.
- The HUD may share the 3D picture's ordering table: no window switch or draw call to tell
  them apart. Tag the primitives allocated while the HUD function runs and switch the view
  per primitive at render time (nuclear_rust_strike `wide.rs`). Clear the tags when the HUD
  begins, not at the frame's end: the allocator reuses addresses every frame.
- Give the HUD the 4:3 projection scale while it runs: it sizes sprites and places marks with
  it, and marks projected that way and drawn unstretched land on the stretched 3D picture.
- Visible-area tables sized at level start (Nuclear Strike's tile count for TileMgr) cannot
  grow later: allocate for at least 16:9 at the start, widen up to that afterwards.
- `window_size()` called from the game thread returned a default (1280x960) in an earlier
  version: the Glide target never followed the real window. Read the size the window's thread
  last drew at.
- Screens with a panel of their own (Nuclear Strike's cockpit HUD modes: a full-screen frame
  around a smaller 3D window; mission menus) stay 4:3: stretched, the panel came out wide and
  its parts tagged as HUD were drawn again in the middle. Switch to 4:3 before the screen
  draws (hook the mode switch), not at the next swap.
- Before widening HUD marks, check whether the HUD projects anything at all: Nuclear Strike's
  HUD never calls a projection (its 3D sprites are sized by the x scale and stay round), so
  there was nothing to move.
- Put the projection's own values back after the picture: Recoil's aim and hit tests turn
  screen points back into directions with them (outside the picture), and left wide the shots
  went the further off the further to the side.
- Not every second view is a view: Recoil's target zoom draws each polygon of the picture a
  second time, cut to a source rectangle and moved in 2D into its box. Map that 2D step into
  the 4:3 middle (and take the source rectangle in the wide picture's columns).
- The mouse: `window.rs` gives the game positions beside its 640 columns where the picture is
  wider (x below 0 or past 639), so a reticle can reach the wide sides. Whatever the game draws
  into its frame buffer is cut to its screen: draw such marks yourself
  (`glide::draw_image`: over the whole target, since the view's viewport cuts anything beside
  it), cut to the rows the game cuts them to.

## Drawing once

- Glide's colour format is grSstWinOpen's cFormat (1 = ABGR): constant, clear, fog and chroma
  key colours come in it (Test Drive 4's gauge needles were blue instead of dark red).
- A texture without alpha drawn as a decal (skid marks: grey YIQ_422) is opaque on the card
  too; `GlideExt::recolour` gives it alpha (it runs again when a later NCC table or palette
  changes the texture's colours). Overlapping blended pieces darken twice where they meet:
  `GlideExt::once` draws such a texture at most once on each pixel (a stencil cleared with
  the buffer).
- Many HUDs draw a panel whole once (after a mode change) and then only the parts that
  change, trusting the card's buffers to keep the rest. Every time the port makes its render
  target anew (aspect, window size, MSAA samples) that panel is gone: find the game's "draw
  everything" flag (Nuclear Strike `[0x51f1b9]`, read by HUDUserDraw_) and set it for the next
  two HUD frames (one per buffer). A test passed at 640x480 only by luck: an extra picture
  between logic frames happened to draw the panel a second time.
- What the 3D lets fall onto such a panel stays there. A game that cuts its polygons to the
  view in software may not cut everything: Recoil's particles are tested at their centre only
  and drawn as squares, so one near the edge reaches over the HUD's bars. Cut Glide's
  triangles to the view's rows while the 3D is drawn (`glide::set_rows`), and turn the cut off
  for anything the game draws outside the view on purpose (Recoil's target zoom box).
- Glide's LFB is handed out for writing filled with `glide::LFB_UNTOUCHED` (565 0x0821), and
  only the words that changed are drawn. A picture the game copies in whole (a photo, a video
  frame) has some pixels of exactly that colour: they are not drawn, and what was there before
  shows through (POD Gold's intro frame: ~500 white dots and dashes in its dark parts). Hook
  the game's copy and give such source colours one step of green more while it runs.

## Game checks

- A mode the game allows at one resolution only (Nuclear Strike: cockpit HUD at 640x480)
  may well work at any: its layout was scaled by the screen size already. Patch the check
  out before compiling (`Game::code_patches`, the old bytes are checked), look for all of them
  (Nuclear Strike had two: one made the panel at level start, one let the key choose the
  mode; with only the second the game read a null panel and crashed).
- Patches written into guest memory after the start do not reach code: it was compiled
  ahead. Code patches go into the image before compiling, and so into the cache key.

## Vsync

- The refreshes come from the display (`vblank::grid`, D3DKMTWaitForVerticalBlankEvent on the
  window's own display: within 0.02 ms of an even grid, 0.15 ms for one in a hundred), from
  nothing else. Two sources that were wrong:
  - the ends of the swaps: a swap waits for a refresh only while another picture is pending. At
    120 pictures a second on 240 Hz they ended anywhere, the grid was lost and found every 30
    swaps and the pace changed with it: 101 pictures a second, 8.3 and 12.3 ms apart, a stutter
    every 0.3 s (POD's issue #22). Swaps without a grid are no sign of a variable refresh either;
  - the compositor (DwmGetCompositionTimingInfo, NULL window): the main display's refreshes
    whatever display the window is on (POD's race, locked to them, ran 2x on 120 Hz beside a 60
    Hz main display), and up to half a refresh off while the pictures go straight to the display.
- Each picture has a refresh, by number (`tween::Turns`): it is swapped halfway before it and
  shows the game at that refresh's time (`Pacer::next_shown`), not at the time of the swap. A
  clock of our own drifts against the display's: a picture near a refresh goes either way
  (Recoil's moving tank lagged and jumped).
- A limit that is no whole fraction of the refresh rate keeps its own average, each picture at
  the refresh next to its turn (`frame_limit::period_on`; rounded up to whole refreshes, 144 on
  480 Hz was 120). A late picture moves only itself, not the turns after it.
- A picture each refresh in fullscreen: the swap paces, no turn of our own, and the driver keeps
  one picture ready (`gl::set_queue`). With glFinish after each swap none is ready, and every
  picture longer than a refresh loses one: POD at 480 Hz, 1.1 ms a picture and one in a hundred
  above 2.08 ms, showed 453 a second, now 478 of 479. (Future Cop's ~472 at 480 Hz, once put
  down to the driver, looks like the same.) A fence after the swap, waited for before the next,
  keeps it at one: without it the driver took several and gave them back in bursts. It costs a
  refresh of delay, so not below 100 Hz.
- With a picture ready the next is shown up to two periods from now: `LogicClock::frame` may run
  the logic that much before it is due. Waiting up to one period emptied the queue at every
  logic frame.
- Never step a game's logic by the count of swaps: a picture that misses its refresh makes the
  game slow; the logic keeps to the clock (GUIDE 8b).
- A display with a variable refresh (G-Sync, FreeSync) has no even blanks, so no grid: the swap
  or the clock paces. Not measured yet.
- In a window the desktop's compositor already keeps tearing away; vsync matters in
  (borderless) fullscreen. With G-Sync/FreeSync there is no tearing below the display's
  maximum anyway: make vsync a setting of its own (off: no cap), not tied to a frame rate.
- Pace before showing (`GlideExt::before_shown`), not after: shown at once, a picture that took
  longer to draw (the logic frame's) came late and the object in it lagged behind.
- A texture another context may be drawing is never uploaded anew: the settings menu flickered
  over the game while the present thread drew it. Two textures in turn, the new one shown when
  its upload is finished (`gl::Gl::overlay`).
- Logic at 60 Hz by our clock on a 59.94 Hz TV: a picture now twice, now not at all. A logic
  frame each refresh instead (`frame_limit::locked`, Motorhead's issue #14).
- With vsync the driver may queue several swaps ahead of the screen: a menu highlight drawn in
  2D followed the mouse that many refreshes late (Future Cop issue #57). 2D frames (menus,
  videos) shown with vsync end with glFinish (`gl::Gl::draw`); 3D pictures are paced by the
  game's frame rate code and left alone.
- Overlays (RTSS) hook SwapBuffers too.

## Modern effects

- **Rule: tell the game's effects apart by the game's own functions, never by colour.**
  Hook the function that draws (or creates) an effect, note which effect is drawing, and tag
  the primitives allocated meanwhile (allocator hook: primitive -> effect; renderer hook: the
  one drawn now). Colour filters failed twice: Future Cop's heat shimmer, and Nuclear
  Strike's dynamic lights, where a boat's wake and water spray (additive, grey-blue) lit the
  water like fire; a "warm only" rule left them half in. Nuclear Strike: all effects are
  pyros drawn by one function (0x430970), the pyro's sequence at +0x38 says which effect;
  a list of sequences gives light (nuclear_rust_strike `lights.rs`).
- Find that function by logging which code allocates the effect primitives (the allocator's
  return address, counted by blend mode), then read its record for a kind/sequence field.
  Debug names help (Nuclear Strike's `pyro*`); the effect kinds usually come from one data
  file and are the same in every level.
- Keep a log of the effects by kind with their counts (`NSTRIKE_LIGHT_LOG=1`) and an
  environment override of the list: the tester names what misbehaves, the log says its kind.
- A primitive finds its display list record by its first vertex through a sorted index, not by
  looking a few records ahead: with the terrain moved to the front a window of 16 lost the
  fog's smoke (not lit, dark).
- Lists kept per picture for the effects (records by position) must be cleared after every
  picture, also when the effects are switched off and no `begin` comes: a stale index into the
  emptied list panicked (Future Cop `effects::record_of`).

## Depth buffer

- Games of the time sort by depth buckets, not a depth buffer: ground tiles painted over
  decals, faces in the wrong order. A depth buffer of our own (Future Cop `zbuffer.rs`), depth
  from each vertex's z taken from the game's projections. Draw the terrain's records first,
  keeping their order and the rest's; semi-transparent decals (oil) go after the terrain, not
  among its tiles (they flickered there).
- Only solid primitives write depth, in a depth-only draw first that discards what is not
  opaque (alpha < 0.75: keyed holes, lattices, and translucent surfaces: the PlayStation's
  semi-transparency at alpha 0x80; a pipe dipping into a translucent pool was cut at its
  surface). Writers write a little farther (0.1%: inside it the game's order decides, coplanar
  surfaces fought under a strict test), test-only primitives (blended, darkening) are pulled
  0.4% nearer.
- A ground point and a model point can land on the same screen place: keep both z with their
  kind, and give a vertex the kind its primitive's other corners have (else a ground tile
  tipped forward over a pickup box).
- The game's own blob shadows under objects (a fan blended ZERO, 1 - SRC_ALPHA) need no depth
  test: their corners are no projected points of their own, the depths found at those screen
  places were other things' (a robot's feet) and the test cut most of the shadow away.

- Software renderers (Ignition, `gpu/scene.rs`, `gpu/render.rs`): the primitive lists are in
  screen space and carry a depth only on some types (perspective triangles), not on affine
  ones, sprites or dots. The faces' builders copy each corner's x and y from the game's array
  of projected points (x, y, z): a map from the screen place to z gives almost every corner its
  true depth, a sprite or a dot by the point it stands at. A corner without a point (a few far
  triangles) takes the mean of its triangle's others.
- Take z from the points even where the primitive has one: Ignition pulls a perspective
  face's z toward its mean between two distances (its fade to affine), and neighbouring faces
  fought.
- Depth on a log scale (log2 z / 17), 1 / z interpolated linearly on the screen
  (`noperspective`), written as `gl_FragDepth`. A bias by the list's order (1% over the whole
  list) keeps the game's order between faces at about the same depth, a real occlusion (a
  tree 8% before the ground) still wins.
- Blending through a table (the game's transparency: a texel that leaves the destination as
  it is): discard such fragments, or their depth hides what is drawn behind them later.
- Primitives with no depth at all are drawn without the test, in the list's order (a batch
  of their own).
- Keep the points after each projection pass, not what is left at the list: Ignition
  projects a frame in several passes into the same buffer, so the car's points were written
  over by the time the list was drawn. The car had no depth, and the tyre marks and ground
  after it passed the ground's depth over it (the car vanished).
- A game that clamps the depth of points behind the camera (Ignition: z = 40, the place far
  off) gives those triangles no true depth: draw them without the test, or the ground under
  the camera hides the car.
- Flat blended things lying on the ground (shadows, tyre marks: objects of their own just
  over or under it) are tested only, a little nearer (0.5%), and write no depth. Tested
  normally they vanished into the ground.

## Shadows

- A shadow map of the game's own triangles (those that write depth) beats a screen-space ray
  march: in the ray march the casters' shapes could not be made out.
- Only what the game draws casts, so the map lacks: faces the game culls as turned away (hook
  its winding test, keep them as cast-only records while the display list has room), things
  just off the screen (draw them again with the projection zoomed out, cast-only: actors,
  static objects, terrain; test each with its sphere swept away from the sun against the
  view), and faces off the screen of things crossing the screen's edge (the game left them out:
  a shed's roof above the picture cast nothing until walked toward). Never cull cast-only
  records by the screen's box (every off-screen caster was lost), draw them after the rest
  (their state changes split batches: 250 -> 350 fps), keep the caster buffer's storage.
  Flat ground never casts.
- Casters out to 40000 units (12000 faded the upper half of the usual view: shadows faded in
  walking forward).
- Fit the map to what is seen (the casters' corners on the screen; depth from all casters):
  texels ~2.8 instead of ~4.5 units. Against crawling edges: the square's side in steps of
  2^(1/4), its corner on texels of a grid fixed in the world, its axes fixed in the world.

## HDR and tone mapping

- A render target made anew when a setting changes (RGBA16F for tone mapping, MSAA samples):
  the post passes' copies and passes must follow the format the target was made in, not the
  setting. A curve chosen mid-frame changed the copies before the target: a multisample blit
  between mismatched formats, one black frame.

## macOS (Apple Silicon)

From future_rust_cop's port (2026-11-24; the kit does not run there yet):
- Windows only on the main thread: the game runs there, its large stack set by the linker
  (`build.rs`: `-stack_size`, 256 MB).
- 16 KB pages: guest memory mappings rounded to them.
- No place below 4 GB for the guest space (`__PAGEZERO` takes it): the base is read at run
  time, not a fixed constant.
- The JIT's code cache works there too; no fault reports (the vectored handler is Windows').
- An app bundle keeps the player's files in ~/Library/Application Support/<game>: Finder hides
  it, so the start window's error has an Open Folder button (Linux: xdg-open).

## Process

- Back up the game's settings files (key bindings!) before tests that start the game; some
  games rewrite them when they are missing.
- A savestate (`platform::savestate`) is the fastest way back to a bug deep in a level.
- Savestates: give a new guest thread its TIB and stack in CreateThread / timeSetEvent, not when
  it first runs: that timing moved every heap block after them, and the check against the saved
  heap failed at random (`platform::thread_stack`, from future_rust_cop).
- Replay a recording (`--record`) with exactly the settings it was made with: another
  window size or renderer switch makes the replay diverge and a savestate not match.
- A logic rate that is not a whole number of ms (36 Hz: 27.78 ms) and game code that counts
  whole ticks from a ms clock: some frames get two ticks, the next none (Ignition's trains
  moved twice, then stood, and jerked back and forth between interpolated pictures). Keep such
  a counter's fraction halfway between whole ticks before each frame; never set it outright,
  it may hold a wait (the trains' after the countdown).
- No environment variables, not even for scripted tests: they stay set until deleted by
  hand and every shell writes them differently, so an old switch changes the next run
  unnoticed. Temporary things are command-line arguments, settings a box in the port's menu,
  cheat keys a Cargo feature (`cheats`, never in a release). GUIDE section 0.
- A report is done when all of it is fixed. "The car is blurry and flickers": fixing the
  wheels and stopping there left the body blurry. Check every part the report names, and
  investigate what turns up along the way instead of mentioning it in passing (GUIDE
  section 0).
- DirectSound with DSSCL_WRITEPRIMARY: the game mixes itself into the primary buffer (Motorhead
  1.0, a block of 4 KB from a 40 ms timer). The primary buffer then gets memory (64 KB) and is
  played like a looping buffer; such a mix is quiet (eight voices added into 16 bits without
  limiting): played 3x louder, peaks rounded off.
- The mixer: games walk the speakers' sources (mixerGetLineInfo by destination, then by
  source index) for "wave out" (sounds) and "compact disc" (music), or ask by component type.
  With only a CD line Motorhead's sound and music options did nothing.
- Another build of the same game (not just linked again: nine months earlier, functions
  changed, in the same link order): `rtools vermatch` pairs functions (equal, then by what
  aligned instructions call and use, then the gaps between pairs in link order by
  similarity) and takes pairs found by hand (`--pairs`, arrays with a length). A function
  reached only through a pointer (Granny's hooked ones: `--seeds` reported all of them "not
  found") is in neither EXE's functions from the entry point: a pair by hand is looked for on
  both sides. Finding the other address: the first bytes with addresses masked out, or the
  delta of the paired functions around it. Data addresses
  from its votes can be a field off: check each one a hook uses. Enable hooks per version
  only after checking the function there (`ver::name`).
- Two builds of one game from one compiler (POD's 3dfx build and its MMX build, 85% of the
  instructions equal): their import thunks (`jmp [slot]`) were in another order, and with the
  slots masked out they all looked the same, so the runs put a reference thunk on another
  function's (a hook's grDepthBufferFunction became grSstScreenHeight; the HUD crashed in
  Glide). `vermap` now keys an instruction through a slot by the import's name and pairs the
  thunks by it. `vermap --check <file>` lists how each address a port uses maps (the sources
  without their comments): code on a matched instruction, data with one delta, or only by
  the run around it. A function only our discovery made (a jump table's case) can be code
  inside a function in the other build: hook functions at their real starts.
- A fault in a hook is not the game's: the fault report names the host code too (`host code
  game.exe+0x...`, look it up in the .pdb), else it blames whatever compiled function lies
  below that address.
- A game may write into a folder its own setup made empty (Motorhead's HiScores after a race):
  our setup copies files, so empty folders are missing. `CreateFileA` makes a missing folder
  inside the game folder when it writes (`kernel32::inside`), and logs every file opened for
  writing, so a refused save shows in the log.
- Start the game from the launcher with `win32::spawn::start`, not `std::process::Command`:
  that hands every inheritable handle down (`CreateProcessW` with `bInheritHandles`), also
  the ones the launcher's OpenGL driver opened (NVIDIA: events and the shader cache's files),
  and the game keeps them until its own end, long after the launcher's. A POD player's
  computer stopped with a blue screen whenever a game started by the launcher ended, never
  when started directly (POD's issue #14; the handles were the one lasting difference).
- A game's first window need not be the one played in: Granny (CRUX, 1997) makes a disabled
  popup of no size first (style 0x88000000, `DefWindowProc` its procedure), the owner of the
  real window. Taken as the main window it swallows every click and key and the menu never
  answers. The main window is the first top-level one that is not disabled
  (`user32::becomes_main`). The sign: `--trace-msg` shows the mouse messages at a window
  that only reaches `DefWindowProcA`.
- A switch can have more cases than any limit guessed: Granny's script interpreter has 709.
  Read to the 512th, the cases behind were never decoded and the game ended with "call to
  unknown address" well into its first scene. A jump table ends at the first word that is no
  code address or at decoded code; `discover::MAX_TABLE` only bounds a run of such words.
- A game can build a window of its own from COMCTL32's controls: Granny's inventory is one
  (a SysListView32 of icons, a toolbar from `CreateToolbarEx`, an image list filled with
  `ImageList_ReplaceIcon`). Missing, the first click on the inventory ends the game ("import
  ... not implemented"). `platform::comctl` keeps the controls and draws their window as a
  panel over the picture (`window::set_panel`, under the overlays); clicks become NM_CLICK,
  NM_RCLICK and WM_COMMAND, a toolbar button's name is asked with TTN_NEEDTEXT.
- A game may read Escape as a character (WM_CHAR 0x1b), not as a key: in `--input` a scripted
  `Escape` is the key alone and skips nothing, `char@1b` does (Granny's logos and intro: the
  menu after 15 s instead of 72). Skip intros in scripted runs, do not wait them out.
