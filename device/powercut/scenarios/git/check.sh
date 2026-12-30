mkdir -p /data
mount /dev/vdb /data || { echo "the file system does not mount"; exit 1; }
cd /data/work
if ! wrong=$(git log --format=%s 2>&1); then
    echo "git log: $(echo "$wrong" | tail -1 | sed 's/[0-9a-f]\{40\}/ID/g')"
    exit 1
fi
if ! wrong=$(git fsck --full 2>&1); then
    echo "git fsck: $(echo "$wrong" | grep -v '^notice' | tail -1 | sed 's/[0-9a-f]\{40\}/ID/g; s/[0-9a-f]\{2\}\/[0-9a-f]\{38\}/ID/g')"
    exit 1
fi
case "$SAID" in
*committed*)
    [ "$(git log -1 --format=%s)" = second ] || { echo "it said committed, and the commit is not there"; exit 2; } ;;
esac
echo "whole, at the commit $(git log -1 --format=%s)"
