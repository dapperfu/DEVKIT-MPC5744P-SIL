# About this demo

This page is a DEVKIT-MPC5744P board. The programs are real firmware for the board's processor, and
the simulator runs them here in your browser. Nothing is sent anywhere.

Choose a program in the list at the top. **RV1** is the potentiometer, **SW1** and **SW2** are the
buttons (also on the photograph), and **D7** is the red, green and blue LED. The **vcan0** panel
shows the CAN frames; with *Signals* it shows their values. The **XCP** view reads and changes
variables while the program runs.

The times below are the board's own. If *actual* at the top is under 1×, your browser runs the board
slower than real time, and everything takes that much longer.

## Hello_World_FreeRTOS

Three FreeRTOS tasks, one for each colour of D7. Red changes every 2 s, green every 1 s, blue every 4 s.

- **Try:** watch the colours mix. There are no inputs, no CAN and no XCP.

## Blink5

Five LEDs on header J1 blink at 2, 4, 8, 16 and 32 Hz, so they count in binary. The red of D7 beats
like a heart, and RV1 dims the blue.

- **Try:** in XCP, change `J1_12_freq_hz` or `J1_12_duty_pct`. Each LED has its own `enabled`, `freq_hz` and `duty_pct`.

## Buttons_Pot_CAN

SW1 switches blue on and off, SW2 switches red, and RV1 dims green. CAN frame `120` reports all of
it every 10 ms.

- **Try:** press SW1, move RV1, and follow both in *Signals*.

## Turn_Signal

The buttons are the stalk of a turn signal: SW1 is left (red), SW2 is right (blue). Green means that
no signal is on. RV1 sets the rate, from 60 to 120 flashes per minute.

- **Tap** a button (under 0.3 s): three flashes, for a lane change.
- **Hold** it longer: the signal stays on until you press the same button again.
- **Both** buttons together: hazard lights. Use the SW1 and SW2 toggles above the board.
- **Try:** in XCP, change `cal_lane_change_flashes`.

## Fault_Manager

RV1 is a sensor that must stay between 200 and 3900. Outside that for 0.5 s, the program
uses a substitute value of 1000 instead (*limp home*). After 2 s back in range it trusts the sensor again.

- **D7:** green is ok, blue is a fault not yet confirmed, red is limp home, red and blue is healing,
  red and green is ok with a fault in the memory.
- **Try:** press SW2 to break the sensor line, and again to repair it. SW1 clears the fault memory.

## HeartBeatCAN

Four counters on CAN: `100` counts up at 1 Hz, `101` down at 2 Hz, `102` up at 10 Hz and `103` down
at 20 Hz. The green of D7 breathes.

- **Try:** turn RV1 up. The breathing goes from 1 to 10 times a second.

## Your own program

**Load file…** takes an `.elf` built for the MPC5744P, with a `.dbc` for its CAN frames and an `.a2l`
for XCP. You can also drop the files on the page.

## Links

The address of this page is a link to what it shows: the program after `#`, the view after `?view=`
(`Board`, `XCP` or `Both`), and the tab of **vcan0** after `can=` (`frames` or `signals`). For
example, `?view=Both&can=signals#Fault_Manager`. Your own files are not in it.

## Fonts

[OpenDyslexic](https://opendyslexic.org) by Abelardo Gonzalez, licensed under
[CC BY 3.0](https://creativecommons.org/licenses/by/3.0/) and based on Bitstream Vera.
Liberation Mono by Red Hat, licensed under the SIL Open Font License 1.1.
Hack by Source Foundry, and Ubuntu by Canonical.
