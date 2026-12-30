mkdir -p /data
mount /dev/vdb /data || { echo "the file system does not mount"; exit 1; }
rm -f /run/redis.sock
sh /data/start.sh || exit 1
count=$(redis-cli -s /run/redis.sock get count)
said=$(printf '%s\n' "$SAID" | grep -c counted)
[ "${count:-0}" -ge "$said" ] || { echo "it said counted $said, and it has ${count:-nothing}"; exit 1; }
echo "whole, counted $count"
