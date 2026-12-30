# Redis that keeps a log of what it is told: FSYNC=always or everysec.
set -e
mkfs.ext4 -q /dev/vdb
mkdir -p /data
# For the whole machine, so that it stays mounted once this script is done.
nsenter -t 1 -m mount /dev/vdb /data
mkdir /data/redis
cat > /data/start.sh <<'SH'
redis-server --dir /data/redis --appendonly yes --appendfsync "${FSYNC:-always}" --save '' \
    --daemonize yes --unixsocket /run/redis.sock --port 0 --logfile /run/redis.log > /dev/null
for _ in $(seq 200); do
    redis-cli -s /run/redis.sock ping 2> /dev/null | grep -q PONG && exit 0
    sleep 0.05
done
echo "redis: $(tail -1 /run/redis.log | cut -c1-120)"
exit 1
SH
sh /data/start.sh
redis-cli -s /run/redis.sock set count 0 > /dev/null
sync
