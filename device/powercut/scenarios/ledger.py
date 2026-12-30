#!/usr/bin/env python3
"""Keeps account of every request it makes of a disk: ledger.py REQUESTS THREADS

Each thread has its own blocks. It writes one, or reads one back and looks
whether what is there is what it wrote there last. Its count of the writes
that were answered has to be the disk's own.
"""
import mmap
import os
import random
import sys
import threading

DISK, BLOCK, BLOCKS = "/dev/vdb", 4096, 64
requests, threads = int(sys.argv[1]), int(sys.argv[2])
wrong, wrote, read = [], [0] * threads, [0] * threads


def work(me):
    disk = os.open(DISK, os.O_RDWR | os.O_DIRECT)
    block = mmap.mmap(-1, BLOCK)
    dice, last = random.Random(me), {}
    for turn in range(requests // threads):
        place = dice.randrange(BLOCKS)
        at = (me * BLOCKS + place) * BLOCK
        if place in last and dice.random() < 0.5:
            block[:] = b"\xff" * BLOCK
            done = os.preadv(disk, [block], at)
            words = f"thread {me} turn {last[place]} block {place};".encode()
            if done != BLOCK or block[:] != (words * (BLOCK // len(words) + 1))[:BLOCK]:
                wrong.append(f"{words!r} was {block[:60]!r}")
            read[me] += 1
        else:
            words = f"thread {me} turn {turn} block {place};".encode()
            block[:] = (words * (BLOCK // len(words) + 1))[:BLOCK]
            if os.pwritev(disk, [block], at) != BLOCK:
                wrong.append(f"{words!r} was not written whole")
            last[place] = turn
            wrote[me] += 1


workers = [threading.Thread(target=work, args=(me,)) for me in range(threads)]
print("began", flush=True)
for worker in workers:
    worker.start()
for worker in workers:
    worker.join()
for line in wrong[:5]:
    print(line)
print(f"wrote {sum(wrote)} read {sum(read)} wrong {len(wrong)}", flush=True)
