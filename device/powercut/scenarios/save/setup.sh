# A file of settings that a program saves anew, in the ways programs do. HOW:
#   over      writes over it
#   rename    writes another and renames it over the first
#   fsync     as rename, with an fsync of the other before
#   directory as fsync, with an fsync of the directory after
set -e
mkfs.ext4 -q /dev/vdb
mkdir -p /data
# For the whole machine, so that it stays mounted once this script is done.
nsenter -t 1 -m mount /dev/vdb /data
cat > /data/save.py <<'PY'
import os, sys

how = sys.argv[1]
new = b"new\n" * 5000
if how == "over":
    with open("/data/settings", "wb") as file:
        file.write(new)
else:
    with open("/data/settings.new", "wb") as file:
        file.write(new)
        file.flush()
        if how in ("fsync", "directory"):
            os.fsync(file.fileno())
    os.rename("/data/settings.new", "/data/settings")
    if how == "directory":
        os.fsync(os.open("/data", os.O_RDONLY))
print("saved", flush=True)
PY
python3 -c 'print("old\n" * 5000, end="", file=open("/data/settings", "w"))'
sync
echo 3 > /proc/sys/vm/drop_caches
