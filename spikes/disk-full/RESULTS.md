# What macOS does with writes to a full volume

**Nothing it accepted is lost, and every sync fails until there is room.** So a disk that is out of
room can be waited out: keep the request, try it again, and the first sync that succeeds covers all
the writes before it.

Measured 2026-12-30, M1 Max, macOS 27.0.1, a 200 MB APFS volume with a sparse 1 GiB file on it
(`run.sh`, two runs):

| | full after | syncs while full | overwrite of an allocated block | once there is room | after a remount |
|---|---|---|---|---|---|
| 4 KiB writes, no sync | ~39 400 writes | all fail, `ENOSPC` | accepted, its sync fails | write and sync succeed | 0 wrong blocks |
| 4 KiB writes, sync every 64 | ~39 390 writes | all fail, `ENOSPC` | accepted, its sync fails | write and sync succeed | 0 wrong blocks |
| 1 MiB writes, no sync | 153 writes | succeed | accepted, its sync succeeds | write and sync succeed | 0 wrong blocks |

- A write can be refused itself (`ENOSPC` from `pwrite`), or be accepted and leave only the sync to
  fail. Both have to be waited out.
- `F_FULLFSYNC` and `fsync` fail alike, and a failed one does not discard what it was to write:
  after room was made, one sync put everything on the disk.

`crates/limina-vmm/src/disk_full.rs` and the block device's `HostFull` callback rest on this.
Not measured: a Mac's own start-up volume, and volumes that are not APFS.
