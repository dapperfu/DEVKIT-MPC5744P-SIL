# DEVKIT-MPC5744P-SIL

A Rust desktop view of the NXP DEVKIT-MPC5744P. Load the `.elf` you would
flash, and it runs on [e200-rs](https://github.com/dapperfu/e200-rs), a simulator of the
chip and board that is built into the program. You can move the
potentiometer slider, press SW1/SW2, watch the RGB LED D7 (red, green and
blue channels), and exchange FlexCAN frames with host SocketCAN, or with
[vcan-rs](#windows) on Windows, in a `candump`-style list.

```bash
devkit-mpc5744p-sil examples/full.toml
```

**[Download the latest release](https://github.com/dapperfu/DEVKIT-MPC5744P-SIL/releases/latest)** for Windows or Ubuntu,
or [run it in the browser](https://dapperfu.github.io/DEVKIT-MPC5744P-SIL/sil/).

## Install

| System | File of the [latest release](https://github.com/dapperfu/DEVKIT-MPC5744P-SIL/releases/latest) |
|---|---|
| Windows 10 and 11, x86-64 | `…-setup.exe`, see [Windows](#windows). It is not signed, so Windows shows a warning before it starts |
| Ubuntu 24.04 and 26.04, x86-64 | `….deb`: `sudo apt install ./<file>` |

Without an argument the program runs the Hello World demo. The examples are in
`/usr/share/devkit-mpc5744p-sil` on Ubuntu; copy that folder to change them or to let them write files.
[All releases](https://github.com/dapperfu/DEVKIT-MPC5744P-SIL/releases) has the last two.

## The two projects

| Project | Role |
|---|---|
| [e200-rs](https://github.com/dapperfu/e200-rs) | The simulator of chip and board, with a test harness built in. Works alone, on the command line, in CI and from Python |
| **DEVKIT-MPC5744P-SIL** (this one) | The window on top of it, on the desktop and as [a web page](#the-simulator-in-one-web-page) |

**e200-rs** executes the instructions of your ELF file. Register accesses reach models of the
peripherals, their signals go through the pads that the firmware configured, and nets connect the pads
to the LEDs, buttons, potentiometer and connectors of the board. Everything shares one virtual time.

**Its harness** is the equipment around the board, inside the simulator. It presses buttons, sets
voltages, sends CAN frames, injects faults and checks the answers, at exact virtual times and
without a special build of the firmware. A test is a YAML file that `e200-sim test` runs, or a program
that controls `e200-sim serve`.

**This program** puts a photograph of the board on that. It drives the same board parts as the harness,
but by hand, and adds host CAN, plots, recordings, screenshots and videos. It contains no chip model
of its own and does not run the YAML tests.

Find out here what your firmware does, then write it down as a scenario in e200-rs, so that it is checked
after every change. The ELF file is the same for both. More in
[ecosystem.md](https://github.com/dapperfu/e200-rs/blob/main/docs/ecosystem.md) of e200-rs.

## Build

```bash
git clone https://github.com/dapperfu/e200-rs ../e200-rs
git clone -b web-client https://github.com/dapperfu/xcp-tools-rs ../../xcp-tools-rs
git clone https://github.com/dapperfu/llvm-gui-rs ../../lldb-gui-rs
make install
```

`make deb` packs the program for Ubuntu, in `build/deb`.

The build takes e200-rs from the folder beside this one, and the two debugging tools from beside the
folder of this one. `ci/get-deps.sh` clones all three. Their submodules are not needed.
To run the program nothing else has to be installed, except LLVM for the Debugger pane. QEMU is no
longer used.

## Choosing a program

**Select ELF…**, in the toolbar and in the **File** menu, loads a program and what is in the same folder:

- the `.a2l` named like the ELF, or the only one there,
- every `.dbc`,
- the source files, there and in the folders below, for the Debugger pane.

## Configuration

There are no command-line options: everything goes in one TOML file, the only
argument (with none, the Hello World demo runs). [examples/](examples) has
`full.toml` (every key, with its default), `screenshot.toml`, `video.toml`,
`record.toml`, `calibration.toml`, `debug.toml`, `two_boards.toml` and `serve.toml`.

| Table | What it sets |
|---|---|
| `[sim]` | `elf` (one, or a list: one board per ELF), `can`, `gdb`, `attach`, `start`, `speed`, `max`, `stop_at`, `exit`, `dbc` |
| `[record]` | `file` (no extension), `formats = ["mf4", "h5"]`, `calibrations` |
| `[calibration]` | `a2l` (default: the ELF's `.a2l`), XCP `cmd_id` / `res_id` (0x7E0 / 0x7E1) |
| `[plot]` | `show`, `window` (time scale in s, default 1), `signals = [{ name = "RV1", axis = "L1" }, ...]` |
| `[panes]` | `board` (default true), `xcp`, `debugger`: the board view and the [debugging panes](#debugging-in-one-window) open at the start |
| `[image]` / `[[image]]` | `file` (.png/.jpg), `time` (s) or `step` (1 ms quanta) |
| `[video]` / `[[video]]` | `file` (.webm VP9 / .mp4 H.264), `start`, `stop` (s), `fps`, `scaled` |
| `[serve]` | `addr`: no window, WebSocket bridge for other programs |

Captures land exactly on time: the harness holds at the step an image or
video frame is due until the window has captured it. A `scaled` video takes
frames on virtual time, so it plays at 1x whatever speed the run had; an
unscaled one follows the wall clock. Videos need `ffmpeg` (`FFMPEG` overrides it).

## Debugging in one window

**📈 XCP** and **🐞 Debugger** in the toolbar open two tools beside the board. Use one or both.

- **🖥 Board** hides the board and its plot, so that XCP and the debugger stand next to each other in
  the whole window.
- **Undock** at the top of a tool moves it to a window of its own, for example on a second screen.
  **Dock** there, or closing that window, puts it back. The tool stays connected all the while.
- **📷 All views** saves each open view, docked or not, to a PNG of its own in the working directory:
  `<program>_<time>s_sil.png`, `_xcp.png` and `_lldb.png`. Each fills the window for a moment while
  virtual time stands still.

**XCP** is [xcp-client](https://github.com/dapperfu/xcp-tools-rs). It connects by itself, straight to the
simulated CAN bus, so it needs no `vcan0`. The variables come from the ELF's `.a2l` or, without one,
from the debug information in the ELF. Its time axis is the virtual time of the board.

**Debugger** is [Periscope](https://github.com/dapperfu/llvm-gui-rs) (lldb-gui-rs): source, breakpoints,
stepping, registers, memory, locals and call stack, on LLDB. It attaches by itself, through a port of
its own; **GDB server** stays free for another debugger, but only one can be attached at a time.

- It needs Linux, `python3`, and LLVM with LLDB for the e200 in `/opt/e200-toolchain`, which is
  installed separately. Without it, the pane says so and everything else works.
- **⟲ Reset** starts the program again and holds it at reset until the debugger is attached.
- Breakpoints are saved in `.periscope.toml` beside the ELF.
- While the debugger holds the program, virtual time stands still. XCP stays connected and waits.

**Time scale** is a duration, 1 s unless changed, and the same for both plots. They scroll with virtual
time: while you step, the last second of the program stays in view. **History** in the XCP pane is
how many seconds of samples are kept.

## Simulator

- The program runs with the `instruction-timed` mode of e200-rs. Its times are repeatable, but
  they are not the times of the chip.
- An access to a part of the chip without a model ends the simulation, and the status line names it.
- Nothing is connected to the headers of the board. An ADC channel on an open pin reads 0, and the status
  line says so once. A program that needs a test harness runs, but its measurements mean nothing.
- How fast it runs depends on the firmware. A program that idles in a simple loop runs many times
  faster than real time, a busy one can be slower. The toolbar shows the measured speed.
- `[sim] gdb` (or **GDB server** in the toolbar) opens a GDB server on 127.0.0.1. The target stops
  when a debugger connects, and goes on when it detaches.
- `[sim] attach` controls an `e200-sim serve` that already runs, such as one that a test started,
  see [examples/attach.toml](examples/attach.toml). The server takes one client at a time, and CAN
  and GDB are up to it.

## Windows

```powershell
make win
```

This builds `build\win\bin\devkit-mpc5744p-sil.exe`, which runs on its own, and
`build\win\devkit-mpc5744p-sil-<tag>_<date><time>[+dirty]-setup.exe`, which installs it.
It needs Rust with the MSVC toolchain, and GNU make, CMake and NSIS from
[MSYS2](https://www.msys2.org), with `usr\bin` and `ucrt64\bin` on the search path:
`pacman -S make mingw-w64-ucrt-x86_64-{cmake,binutils,nsis}`.

The installer proposes `C:\e200-toolchain`: the program goes to `bin`, beside
the rest of the toolchain, and the examples to `share\devkit-mpc5744p-sil`. No administrator
rights are needed. `setup.exe /S /D=C:\folder` asks nothing. `make install` only copies the
program to `C:\e200-toolchain\bin` (`PREFIX` changes the folder).

Windows has no SocketCAN. The CAN interfaces are those of
vcan-rs, under the same names:

1. Start **Virtual CAN Manager**, which starts the broker and the gateway, or run
   `vcanctl up` and keep `vcan-gateway` running. Both are needed.
2. Use `can = "vcan0"`, or choose the interface in the toolbar while the simulation is stopped.
3. `vcanctl dump vcan0` shows the board's frames, and `vcanctl send vcan0 123#DEADBEEF`
   sends one to it.

As on Linux, `can = "auto"` takes `can0` first. If that is a started adapter, the
simulated board transmits on the real bus.

Without vcan-rs the simulation still runs, and the toolbar says why CAN is not connected.
Only classical data frames pass, no remote or CAN FD frames.

`[sim] attach` takes only `tcp:HOST:PORT` on Windows, not a Unix socket.

## Toolbar

Top row runs the simulation: Run/Stop/Step, **Speed** (a multiple of real
time) with **max**, the measured speed-up, virtual time, Power on/off.
Bottom row [chooses the program](#choosing-a-program), gets data out and sets connections: Screenshot (PNG), Video
(WebM, with **scaled**), Record/Save, GDB server, CAN bus.

## Plot

The right-hand panel lists the channels (board signals, and calibrations as
they are seen) in a table. Its first four columns, L1 L2 R1 R2, put the
channel on the Left1, Left2, Right1 or Right2 Y axis. Each axis scales itself
and is drawn only if it has a channel. **Time scale** is the time across the plot, up to the 60 s that are kept.

## Recording signals and calibrations

Recording takes one sample at every 1 ms SYNC (`D7_red`, `D7_green`,
`D7_blue`, `SW1`, `SW2`, `RV1`, against `time` in seconds of virtual time) and
logs XCP calibrations. When an XCP master on the bus reads a calibration
(UPLOAD) or changes it (DOWNLOAD), it is named from the A2L and stored with
its value. Saving writes MDF4 and HDF5:

```
/signals/time, /signals/<name>
/calibration/<name>/{time,value,write}      write: 0 = read, 1 = changed
/calibration/events/{time,name,address,value,write}
```

MDF4 holds the signals in data group 1 and one data group per calibration.
To plot a recording, use `examples/read_h5.py` or `examples/read_h5.m` (MATLAB `h5read` works directly).
The HDF5 library is built statically by `hdf5-metno` (needs CMake and a C compiler).

## The simulator in one web page

[sil/ on the Pages site](https://dapperfu.github.io/DEVKIT-MPC5744P-SIL/sil/) is the whole simulator in one HTML file: the chip and
board (e200-rs, compiled to WebAssembly), six programs, and a CAN bus. Save it to open it from disk.
The [pages workflow](.github/workflows/pages.yml) builds and publishes it, so it is not in Git. It needs no server and no installation, and it makes no network connection.

- **Programs**: `Hello_World_FreeRTOS`, `Blink5`, `Buttons_Pot_CAN`, `Turn_Signal`, `Fault_Manager`
  and `HeartBeatCAN` are included. **About Demo** says what each one does and what to try (text in
  [docs/wasm/about.md](docs/wasm/about.md)). **Load file…**, or dropping a file on the page, runs
  your own; the file stays in the browser.
- **Links**: an anchor opens a program, `view=` a view (`Board`, `XCP` or `Both`) and `can=` a tab of
  vcan0 (`frames` or `signals`), for example
  [sil/index.html?view=Both&can=signals#Fault_Manager](https://dapperfu.github.io/DEVKIT-MPC5744P-SIL/sil/index.html?view=Both&can=signals#Fault_Manager).
  The address follows what you choose in the page, so copy it to share. It cannot carry your own files.
- **Font and colours**: at the right of the toolbar, OpenDyslexic, Hack or Liberation Mono in 8, 10 or
  12 pt, and **Light** or **Dark**. The fonts are in the page (from [docs/wasm/fonts](docs/wasm/fonts), with their licences).
- **Controls**: Run/Stop/Step/Reset, Speed, RV1, SW1 and SW2. D7 and the LEDs on J1 are shown.
  The board starts upright, with RV1 and D7 at the top; **Rotate** turns it 90° clockwise.
  The SW1 and SW2 toggles stay on; the buttons on the photograph are on only while you press them.
- **vcan0**: a CAN bus that exists only in the page, not a SocketCAN interface. It lists the frames
  of the board, and the page sends its own, once or repeatedly, in the notation of `cansend`
  (`7E0#FF00`; 8 digits for an extended ID; `123#R4` for a remote frame). CAN FD frames can be
  received but not sent.
- **DBC**: the frames are decoded into named signals, with units and value names, in **Frames** and
  **Signals**. The programs that send frames bring their `.dbc`; **Load file…** takes yours, together
  with the ELF or later.
- **XCP** (tab **XCP**, or **Both** for board and XCP side by side): the client
  [xcp-client](https://github.com/dapperfu/xcp-tools-rs) in the page, connected to the board over
  `vcan0`. It reads and writes calibrations and plots measurements. The variables come from the debug
  information in the ELF; an `.a2l` loaded after it replaces them. All included programs but
  `Hello_World_FreeRTOS` and `HeartBeatCAN` have an XCP server. Calibrations last until Reset.

The page has no GDB server and no recording. Programs run slower than in the desktop program, and
the simulation pauses while the tab is in the background. The browser needs WebAssembly, WebGL and
`DecompressionStream`.

To build it yourself, as `docs/sil/index.html` (source in [docs/wasm](docs/wasm); the board code is shared, in `src/chip.rs`):

```bash
rustup target add wasm32-unknown-unknown && cargo install wasm-bindgen-cli --version 0.2.129 --locked
make web
```

`[serve]` (`examples/serve.toml`) still runs the desktop simulator without a window and offers it
over WebSocket as JSON, for your own clients. The page does not use it.

## Releases

1. Set the version in `Cargo.toml` and run `cargo check`, which updates `Cargo.lock`. Commit both.
2. `git tag v0.1.0 && git push origin v0.1.0`, with that version.

The [release workflow](.github/workflows/release.yml) builds the installer and the `.deb`, installs and runs both,
publishes them and deletes all but the last two releases. The tags stay. The branch of e200-rs that
the workflows build with is in [ci/get-deps.sh](ci/get-deps.sh). The commit of xcp-tools-rs is in `docs/wasm/Cargo.lock`;
`cargo update xcp-client` in `docs/wasm` takes the newest.

## Screenshots

`Hello_World_FreeRTOS.elf` running in real-time lockstep. Its three tasks
toggle red every 1000 ms, green every 500 ms and blue every 250 ms:

![Board view with all three D7 colours on](docs/img/helloworld-all-on.png)

<img src="docs/img/helloworld-d7.gif" alt="D7 cycling through colour combinations" width="300">

![D7 states: red, red+green, green, green+blue, all three, red+blue, off](docs/img/helloworld-d7-states.png)

Frames sent with `cansend vcan0` show up in the CAN traffic panel:

![Board view with CAN traffic panel](docs/img/board-can.png)

## Earlier projects

This program used QEMU before e200-rs. The fork is [qemu-powerpc-e200-eabi](https://github.com/dapperfu/qemu-powerpc-e200-eabi),
and [qemu-eabivle-sil](https://github.com/dapperfu/qemu-eabivle-sil) is the test harness for it. Neither is needed here.
