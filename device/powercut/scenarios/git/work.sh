# One commit, made as anyone makes one, and then some work elsewhere.
cd /data/work
echo changed >> numbers
git add numbers
git commit -qm second && echo committed
sleep "${THEN:-0}"
