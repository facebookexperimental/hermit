#!/usr/bin/python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This source code is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.


import datetime
import sys


def millis():
    return datetime.datetime.now().timestamp() * 1000


def do_work():
    # A small chunk of ordinary work between clock checks, as a real
    # program would do. Checking the clock in a tight loop instead would
    # spend most of the run inside Hermit: virtual time advances only
    # about 17 microseconds per poll, but every poll is a trapped
    # clock_gettime, so the default run needed roughly 57,000 of them.
    # This chunk retires roughly 9,000 conditional branches (about
    # 90 microseconds of virtual time), which keeps the clock checks
    # frequent -- well over a hundred per 20 ms dot -- while the guest,
    # rather than the tracer, does most of the running. The arithmetic
    # is pure, so it adds no syscalls and no nondeterminism.
    total = 0
    for i in range(64):
        total += (total + i * 3) & 0xFFFFFFFF
    return total


# `numdots` dots are printed, each after `step` milliseconds of Hermit's
# deterministic virtual time have elapsed in the busy-wait below. Keep the
# original defaults for every caller, while allowing expensive backends to
# exercise several complete intervals without multiplying VM exits needlessly.
numdots = int(sys.argv[1]) if len(sys.argv) > 1 else 50
step = int(sys.argv[2]) if len(sys.argv) > 2 else 20

start = millis()
prev = start

print("[", end="", flush=True)
for _x in range(numdots):
    current = millis()
    while current - prev < step:
        do_work()
        current = millis()
    print(".", end="", flush=True)
    prev = current

print("]", flush=True)
