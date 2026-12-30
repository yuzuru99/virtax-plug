mkdir -p /data
mount /dev/vdb /data || { echo "the file system does not mount"; exit 1; }
sound=$(sqlite3 /data/bank.db 'PRAGMA integrity_check;' 2>&1 | head -1)
[ "$sound" = ok ] || { echo "sqlite: $sound"; exit 1; }
all=$(sqlite3 /data/bank.db 'SELECT sum(money) FROM account;' 2>&1)
[ "$all" = 1000 ] || { echo "the money is $all, not 1000"; exit 1; }
moved=$(( ($(sqlite3 /data/bank.db "SELECT money FROM account WHERE name = 'b';") - 500) / 100 ))
said=$(printf '%s\n' "$SAID" | grep -c moved)
[ "$moved" -ge "$said" ] || { echo "it said moved $said times, and $moved are there"; exit 2; }
echo "whole, moved $moved"
