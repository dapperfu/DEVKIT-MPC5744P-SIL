# DEVKIT-MPC5744P-SIL

A Rust desktop view of the NXP DEVKIT-MPC5744P. Load the `.elf` you would
flash, and it runs on the emulated e200z4 under QEMU. You can move the
potentiometer slider, press SW1/SW2, watch the RGB LED D7 (red, green and
blue channels), and exchange FlexCAN frames with host SocketCAN in a
`candump`-style list.

```bash
devkit-mpc5744p-sil Hello_World_FreeRTOS/Hello_World_FreeRTOS.elf --can vcan0
```

Give several ELFs to run one board per ELF, each in its own window with its
own QEMU, all on the same CAN interface (`--record run.mf4` becomes
`run_ECM1.mf4`, `run_ECM2.mf4`, ...):

```bash
devkit-mpc5744p-sil ECM1.elf ECM2.elf --can vcan0
```

Docs: https://dapperfu.github.io/DEVKIT-MPC5744P-SIL/ (served from `docs/`).

## Recording signals

**Record → Start recording** takes one sample at every 1 ms lockstep SYNC:
`D7_red`, `D7_green`, `D7_blue`, `SW1`, `SW2` and `RV1`, against a `time`
master channel in seconds of virtual time. **Stop and save…** writes an ASAM
MDF 4.10 file (`.mf4`) or an HDF5 file (`.h5`), depending on the extension you choose.
`--record FILE` starts recording at launch and saves to FILE on exit.

```bash
devkit-mpc5744p-sil Hello_World_FreeRTOS/Hello_World_FreeRTOS.elf --record run.mf4
```

```python
from asammdf import MDF
df = MDF("run.mf4").to_dataframe()

import h5py
with h5py.File("run.h5") as f:
    t, red = f["signals/time"][:], f["signals/D7_red"][:]
```

The HDF5 library is built statically by the `hdf5-metno` crate (CMake and a C
compiler are needed for the first build).

## Running from the web

The board view also builds to WebAssembly ([docs/wasm](docs/wasm)) and is published at `docs/sil/`.
A browser can't start QEMU, so QEMU and the harness lockstep run on a host under the bridge,
and the page talks to it over WebSocket:

```bash
devkit-mpc5744p-sil Hello_World_FreeRTOS/Hello_World_FreeRTOS.elf --serve 127.0.0.1:8765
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
| [qemu-powerpc-e200-eabi](https://github.com/dapperfu/qemu-powerpc-e200-eabi) | The emulator that drives the stack: e200z4/VLE, `devkit-mpc5744p`, SIL bridge, FlexCAN bound to SocketCAN | [site](https://dapperfu.github.io/qemu-powerpc-e200-eabi/) |
| [qemu-eabivle-sil](https://github.com/dapperfu/qemu-eabivle-sil) | Abstract HIL in software: CAN, ADC, GPIO, PIT, PWM, UART/LIN; benchmarks the stack by running all of the Examples | [site](https://dapperfu.github.io/qemu-eabivle-sil/) |
| **DEVKIT-MPC5744P-SIL** (this repo) | This GUI | [site](https://dapperfu.github.io/DEVKIT-MPC5744P-SIL/) |
