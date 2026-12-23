# DEVKIT-MPC5744P-SIL

A Rust desktop view of the NXP DEVKIT-MPC5744P. Load the `.elf` you would
flash, and it runs on the emulated e200z4 under QEMU. You can move the
potentiometer slider, press SW1/SW2, watch the RGB LED D7 (red, green and
blue channels), and exchange FlexCAN frames with host SocketCAN in a
`candump`-style list.

```bash
devkit-mpc5744p-sil Hello_World_FreeRTOS/Hello_World_FreeRTOS.elf --can vcan0
```

Docs: https://dapperfu.github.io/DEVKIT-MPC5744P-SIL/ (served from `docs/`).

## Sister projects

| Repository | Role | Docs |
|---|---|---|
| [qemu-powerpc-e200-eabi](https://github.com/dapperfu/qemu-powerpc-e200-eabi) | The emulator that drives the stack: e200z4/VLE, `devkit-mpc5744p`, SIL bridge, FlexCAN bound to SocketCAN | [site](https://dapperfu.github.io/qemu-powerpc-e200-eabi/) |
| [qemu-eabivle-sil](https://github.com/dapperfu/qemu-eabivle-sil) | Abstract HIL in software: CAN, ADC, GPIO, PIT, PWM, UART/LIN; benchmarks the stack by running all of the Examples | [site](https://dapperfu.github.io/qemu-eabivle-sil/) |
| **DEVKIT-MPC5744P-SIL** (this repo) | This GUI | [site](https://dapperfu.github.io/DEVKIT-MPC5744P-SIL/) |
