# A repository with one commit, all of it on the medium.
set -e
mkfs.ext4 -q /dev/vdb
mkdir -p /data
# For the whole machine, so that it stays mounted once this script is done.
nsenter -t 1 -m mount /dev/vdb /data
git config --global user.name someone
git config --global user.email someone@example.com
git config --global init.defaultBranch main
git config --global safe.directory '*'
[ -z "$FSYNC" ] || git config --global core.fsync "$FSYNC"
git init -q /data/work
cd /data/work
seq 1000 > numbers
git add numbers
git commit -qm first
sync
echo 3 > /proc/sys/vm/drop_caches
