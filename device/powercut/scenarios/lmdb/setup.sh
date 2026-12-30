# LMDB as it comes: each transaction flushed.
set -e
mkfs.ext4 -q /dev/vdb
mkdir -p /data
# For the whole machine, so that it stays mounted once this script is done.
nsenter -t 1 -m mount /dev/vdb /data
cat > /data/put.py <<'PY'
import lmdb

store = lmdb.open("/data/store", map_size=16 << 20)
for turn in range(1, 4):
    with store.begin(write=True) as change:
        change.put(b"left", b"%d" % turn)
        change.put(b"right", b"%d" % turn)
    print("put", turn, flush=True)
PY
python3 -c '
import lmdb
store = lmdb.open("/data/store", map_size=16 << 20)
with store.begin(write=True) as change:
    change.put(b"left", b"0")
    change.put(b"right", b"0")'
sync
echo 3 > /proc/sys/vm/drop_caches
