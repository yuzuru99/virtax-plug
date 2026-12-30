mkdir -p /data
mount /dev/vdb /data || { echo "the file system does not mount"; exit 1; }
python3 - <<'PY'
import os, sys, lmdb

try:
    store = lmdb.open("/data/store", map_size=16 << 20).begin()
    left, right = int(store.get(b"left")), int(store.get(b"right"))
except Exception as error:
    print("lmdb:", type(error).__name__, str(error)[:120])
    sys.exit(1)
said = sum(line.startswith("put ") for line in os.environ["SAID"].splitlines())
if left != right:
    print(f"half a transaction is there: {left} and {right}")
    sys.exit(1)
if left < said:
    print(f"it said {said} were put, and {left} are there")
    sys.exit(2)
print(f"whole, {left} put")
PY
