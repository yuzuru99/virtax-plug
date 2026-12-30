for turn in 1 2 3; do
    redis-cli -s /run/redis.sock incr count | grep -q "$turn" && echo "counted $turn"
done
