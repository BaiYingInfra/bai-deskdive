#!/usr/bin/python3 -B
"""Stand in for the native decoder on the private portal's authorized socket."""
import os
import struct
import sys

assert sys.argv[1:] == ["--deskdive-pipewire-capture", "target-object=777"]
mode = os.read(3, 1)
for seq in range(7):
    assert sys.stdin.buffer.read(12) == struct.pack(">IQ", 8, seq)
    if seq == 0:
        os.write(1, struct.pack(">II", 4, os.getpid()))
    elif mode in (b"c", b"e"):
        os.write(1, struct.pack(">IQB", 9, seq, 2 if mode == b"c" else 3))
        break
    elif seq == 6:
        # Acknowledge the stalled request over the remote. The supervisor
        # must cancel and reap us before the desktop reports idle.
        os.write(3, struct.pack(">I", os.getpid()))
        break
    else:
        assert mode == b"r"
        w, h = (4, 2) if seq < 4 else (6, 3)
        os.write(1, struct.pack(">IQII", 16, seq, w, h))
        if seq != 1:
            pixels = bytes([seq, 0, 0, 255]) * (w * h)
            os.write(1, struct.pack(">I", len(pixels)) + pixels)
sys.stdin.buffer.read(1)
