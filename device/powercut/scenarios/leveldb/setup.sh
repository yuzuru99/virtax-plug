# LevelDB, written with SYNC=yes (each write flushed) or no.
set -e
mkfs.ext4 -q /dev/vdb
mkdir -p /data
# For the whole machine, so that it stays mounted once this script is done.
nsenter -t 1 -m mount /dev/vdb /data
cat > /data/put.py <<'PY'
import os, plyvel

store = plyvel.DB("/data/store", create_if_missing=True)
sync = os.environ.get("SYNC", "yes") == "yes"
for turn in range(1, 4):
    with store.write_batch(sync=sync) as batch:
        batch.put(b"left", b"%d" % turn)
        batch.put(b"right", b"%d" % turn)
    print("put", turn, flush=True)
PY
python3 -c '
import plyvel
store = plyvel.DB("/data/store", create_if_missing=True)
store.put(b"left", b"0", sync=True)
store.put(b"right", b"0", sync=True)'
sync
echo 3 > /proc/sys/vm/drop_caches
