#!/bin/bash
set -e

IMG=/var/tmp/trees.img
MNT=/mnt/b
ROOT=$(cd "$(dirname "$0")/.." && pwd)

if ! mountpoint -q $MNT; then
    [ -f $IMG ] || { truncate -s 10G $IMG; mkfs.btrfs -q $IMG; }
    mkdir -p $MNT
    mount -o loop,user_subvol_rm_allowed $IMG $MNT
fi

if [ ! -d $MNT/proj ]; then
    btrfs subvolume create $MNT/proj
    cargo init -q $MNT/proj
    git -C $MNT/proj -c user.name=dev -c user.email=dev@localhost add -A
    git -C $MNT/proj -c user.name=dev -c user.email=dev@localhost commit -qm init
    (cd $MNT/proj && cargo build -q)
fi
mkdir -p $MNT/snapshots $MNT/sccache

mkdir -p $MNT/proj/.claude/hooks
cp $ROOT/trees/hooks/*.sh $MNT/proj/.claude/hooks/
jq '.env = {"TREES_SOCK": "/tmp/trees.sock", "TREES_VIRTUAL": "/mnt/b/proj", "TREES_SNAPSHOTS": "/mnt/b/snapshots"}' \
    $ROOT/trees/hooks/settings.json > $MNT/proj/.claude/settings.json

(cd $ROOT/trees && cargo build -q)
ln -sf $ROOT/trees/target/debug/client /usr/local/bin/trees-client
ln -sf $ROOT/trees/target/debug/trees /usr/local/bin/trees
