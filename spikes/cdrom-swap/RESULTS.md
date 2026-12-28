# Changing a CD-ROM's disc while the guest runs

Question: a CD-ROM drive is a read-only virtio-blk device. If the host puts another image behind
it and raises the config-change interrupt, does a stock Linux guest see the new disc?

Vehicle: `swap.sh`, on the throwaway Debian 13 guest of `spikes/growfs-guest` (kernel 6.12.122,
stock virtio-blk), booted through the firmware with `a.iso` (900 KiB) in the drive.

The guest's boot scripts and the recipe for its image (`spikes/growfs-guest`) belong to a
separate change. Until that lands, `swap.sh` records the steps and does not run from this tree.

Measured 2026-12-28:

| step | `lsblk` size, label | guest reads |
|---|---|---|
| as booted | 921600 `DISCA` | `who.txt` = "disc A" |
| `limina cdrom --insert b.iso` | 25219072 `DISCB` | "disc B"; `big.bin` sha256 equals the host's |
| `limina cdrom --eject` | 0, still `DISCB` | mount fails (`limit=0`) |
| guest `reboot`, drive empty | 0 | the relaunched worker boots with the empty drive |
| `--insert a.iso` | 921600, no label | "disc A" |

The guest's log on the first change: `virtio_blk virtio7: [vdb] new size: 49256 512-byte logical
blocks`, `vdb: detected capacity change from 1800 to 49256`. Refused, with the reason: an image
the VM already has attached, and a drive it does not have.

The label `lsblk` shows is udev's, and it lags: the kernel announces the new size but udev does
not always probe the device again, so an ejected drive kept its last label and a disc put into
an empty drive showed none. The size and the contents were right each time.

## Booting from the disc when the disk has a system (2026-12-28)

The firmware tries an installed system before a disc, so an ISO beside an installed disk never
booted. With `--boot-cdrom` it tries the disc's loader first. Same guest disk (Debian 13 installed),
`debian-13.8.0-arm64-netinst.iso` in the drive, serial console read after 40 s:

| start | firmware | then |
|---|---|---|
| as before | `cardea: booting the default loader` | the installed Debian |
| `--boot-cdrom` | `cardea: booting the disc's loader` | the ISO's GRUB 2.12 menu, waiting for Enter |

The menu's entries are not on the serial line, so "it is the installer's menu" rests on the
loader the firmware named and on the installed image's GRUB showing no menu.

Found on the way, not fixed: a disc made by copying the installed disk's own EFI partition
makes the firmware take a synchronous exception (ELR 0xbef9367c, FAR 0xd5033fdfd5033faf) once
its GRUB goes on to the kernel on the other disk. It does so with and without `--boot-cdrom`
(put first with `--disk <disc>:ro --disk <installed>` and no option, the same), so it is older
than this change; the same disc beside a blank disk stops at a `grub>` prompt without it.

Not measured: a guest other than Linux 6.12; a qcow2 image (the change opens raw only); what a
guest that still has the old disc mounted goes on to read. In one try it read the new disc's
file, which proves nothing: the guest is not asked, and is expected to unmount first.
