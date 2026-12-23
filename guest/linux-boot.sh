#!/bin/sh
# Start Android 17 on its own Linux kernel (a prototype: no screen yet).
#   guest/linux-boot.sh <hf> <image dir, with kernel-ranchu> <work dir> [seconds]
# The work dir needs data.img (ext4), cache.img (empty), metadata.img (a copy
# of the image's encryptionkey.img) and boot.cfg (androidboot.x="y" lines).
hf=$1 z=$2 w=$3
exec "$hf" linux "$z/kernel-ranchu" --initrd "$z/ramdisk.img" --bootconfig "$w/boot.cfg" \
    --cpus 4 --mb 3000 --seconds "${4:-40}" \
    --rodisk 3:"$z/system.img" --disk 4:"$w/cache.img" --disk 5:"$w/data.img" --disk 6:"$w/metadata.img" \
    --append "loglevel=7 printk.devkmsg=on"
