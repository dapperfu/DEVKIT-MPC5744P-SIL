"""Plot a recording: python3 examples/read_h5.py examples/out/record.h5"""
import sys

import h5py
import matplotlib.pyplot as plt

with h5py.File(sys.argv[1] if len(sys.argv) > 1 else "examples/out/record.h5") as f:
    sig = f["signals"]
    t = sig["time"][:]
    fig, (a, b) = plt.subplots(2, sharex=True)
    for name in ("D7_red", "D7_green", "D7_blue"):
        a.step(t, sig[name][:], where="post", label=name)
    a.legend()
    b.plot(t, sig["RV1"][:], label="RV1 [counts]")
    for name, g in f["calibration"].items():
        if name != "events":
            b.step(g["time"][:], g["value"][:], where="post", label=f"{name} (cal)")
    b.legend()
    b.set_xlabel("time [s]")
    plt.show()
