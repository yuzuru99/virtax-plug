set -e
mkfs.ext4 -q /dev/vdb
mkdir -p /data
# For the whole machine, so that it stays mounted once this script is done.
nsenter -t 1 -m mount /dev/vdb /data
sqlite3 /data/bank.db "
    PRAGMA journal_mode=${JOURNAL:-DELETE};
    CREATE TABLE account (name TEXT PRIMARY KEY, money INTEGER);
    INSERT INTO account VALUES ('a', 500), ('b', 500);"
sync
echo 3 > /proc/sys/vm/drop_caches
