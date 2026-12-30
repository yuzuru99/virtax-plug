mkdir -p /data
mount /dev/vdb /data || { echo "the file system does not mount"; exit 1; }
python3 - <<'PY'
import os, sys

there = open("/data/settings", "rb").read()
old, new = b"old\n" * 5000, b"new\n" * 5000
if there == new:
    print("whole, the new settings")
elif there != old:
    print("the settings are %s" % ("empty" if not there else "neither the old nor the new"))
    sys.exit(1)
elif "saved" in os.environ["SAID"]:
    print("it said saved, and the settings are the old ones")
    sys.exit(2)
else:
    print("whole, the old settings")
PY
