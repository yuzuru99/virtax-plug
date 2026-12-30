# A journal of five records and a mark, on the bare disk. HOW=wrong writes the
# mark with the records and flushes once; HOW=right flushes between them.
cat > /root/journal.py <<'PY'
import mmap, os, sys

BLOCK = 4096
disk = os.open("/dev/vdb", os.O_RDWR | os.O_DIRECT)

def write(at, words):
    block = mmap.mmap(-1, BLOCK)
    block.write(words.ljust(BLOCK, b"."))
    os.pwritev(disk, [block], at * BLOCK)

def read(at):
    block = mmap.mmap(-1, BLOCK)
    os.preadv(disk, [block], at * BLOCK)
    return block[:]

if sys.argv[1] == "write":
    for at in range(1, 6):
        write(at, b"record %d" % at)
    if sys.argv[2] == "right":
        os.fsync(disk)
    write(0, b"committed")
    os.fsync(disk)
    print("saved", flush=True)
else:
    committed = read(0).startswith(b"committed")
    records = sum(read(at).startswith(b"record %d" % at) for at in range(1, 6))
    if committed and records < 5:
        print(f"committed with {records} of 5 records")
        sys.exit(1)
    if "saved" in os.environ["SAID"] and not committed:
        print("it said saved, and nothing is")
        sys.exit(2)
    print("committed" if committed else f"not committed, {records} records")
PY
