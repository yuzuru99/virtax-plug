# Money goes from one account to the other, twice.
for turn in 1 2; do
    sqlite3 /data/bank.db "
        PRAGMA synchronous=${SYNC:-FULL};
        BEGIN;
        UPDATE account SET money = money - 100 WHERE name = 'a';
        UPDATE account SET money = money + 100 WHERE name = 'b';
        COMMIT;" && echo "moved $turn"
done
