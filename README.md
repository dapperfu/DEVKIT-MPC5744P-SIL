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

## Build

```bash
git clone https://github.com/dapperfu/e200-rs ../e200-rs
make install
```

The build takes e200-rs from the folder beside this one. Its submodules are not needed.
Nothing else has to be installed to run the program: QEMU is no longer used.

## Configuration

There are no command-line options: everything goes in one TOML file, the only
argument (with none, the Hello World demo runs). [examples/](examples) has
`full.toml` (every key, with its default), `screenshot.toml`, `video.toml`,
`record.toml`, `calibration.toml`, `two_boards.toml` and `serve.toml`.

| Table | What it sets |
|---|---|
| `[sim]` | `elf` (one, or a list: one board per ELF), `can`, `gdb`, `attach`, `start`, `speed`, `max`, `stop_at`, `exit`, `dbc` |
| `[record]` | `file` (no extension), `formats = ["mf4", "h5"]`, `calibrations` |
| `[calibration]` | `a2l` (default: the ELF's `.a2l`), XCP `cmd_id` / `res_id` (0x7E0 / 0x7E1) |
| `[plot]` | `show`, `window` (s), `signals = [{ name = "RV1", axis = "L1" }, ...]` |
| `[image]` / `[[image]]` | `file` (.png/.jpg), `time` (s) or `step` (1 ms quanta) |
| `[video]` / `[[video]]` | `file` (.webm VP9 / .mp4 H.264), `start`, `stop` (s), `fps`, `scaled` |
| `[serve]` | `addr`: no window, WebSocket bridge for the browser view |

Captures land exactly on time: the harness holds at the step an image or
video frame is due until the window has captured it. A `scaled` video takes
frames on virtual time, so it plays at 1x whatever speed the run had; an
unscaled one follows the wall clock. Videos need `ffmpeg` (`FFMPEG` overrides it).

## Simulator

- The program runs with the `instruction-timed` mode of e200-rs. Its times are repeatable, but
  they are not the times of the chip.
- An access to a part of the chip without a model ends the simulation, and the status line names it.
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
Bottom row gets data out and sets connections: Screenshot (PNG), Video
(WebM, with **scaled**), Record/Save, GDB server, CAN bus.

## Plot

The right-hand panel lists the channels (board signals, and calibrations as
they are seen) in a table. Its first four columns, L1 L2 R1 R2, put the
channel on the Left1, Left2, Right1 or Right2 Y axis. Each axis scales itself
and is drawn only if it has a channel.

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

## Running from the web

The board view also builds to WebAssembly ([docs/wasm](docs/wasm)) and is published at `docs/sil/`.
The simulation runs on a host under the bridge, and the page talks to it over WebSocket:

```bash
devkit-mpc5744p-sil examples/serve.toml
```

Then open `sil/` on the Pages site (or `docs/sil/index.html` served locally). It connects to
`ws://localhost:8765`; add `?bridge=ws://HOST:PORT` to point it at another host. The page has
Run/Stop/Step, the SW1/SW2 toggles, RV1 and the CAN log. To rebuild it:

```bash
rustup target add wasm32-unknown-unknown && cargo install trunk
make web
```

## Screenshots

`Hello_World_FreeRTOS.elf` running in real-time lockstep. Its three tasks
toggle red every 1000 ms, green every 500 ms and blue every 250 ms:

![Board view with all three D7 colours on](docs/img/helloworld-all-on.png)

<img src="docs/img/helloworld-d7.gif" alt="D7 cycling through colour combinations" width="300">

![D7 states: red, red+green, green, green+blue, all three, red+blue, off](docs/img/helloworld-d7-states.png)

Frames sent with `cansend vcan0` show up in the CAN traffic panel:

![Board view with CAN traffic panel](docs/img/board-can.png)

## Sister projects

| Repository | Role | Docs |
|---|---|---|
| [e200-rs](https://github.com/dapperfu/e200-rs) | The simulator in this program: MPC5744P and MPC5748G with their DEVKIT boards | [docs](https://github.com/dapperfu/e200-rs/tree/main/docs) |
| [qemu-powerpc-e200-eabi](https://github.com/dapperfu/qemu-powerpc-e200-eabi) | A QEMU fork with the same board, which this program used before | [site](https://dapperfu.github.io/qemu-powerpc-e200-eabi/) |
| [qemu-eabivle-sil](https://github.com/dapperfu/qemu-eabivle-sil) | Abstract HIL in software: CAN, ADC, GPIO, PIT, PWM, UART/LIN; benchmarks the stack by running all of the Examples | [site](https://dapperfu.github.io/qemu-eabivle-sil/) |
| **DEVKIT-MPC5744P-SIL** (this repo) | This GUI | [site](https://dapperfu.github.io/DEVKIT-MPC5744P-SIL/) |
