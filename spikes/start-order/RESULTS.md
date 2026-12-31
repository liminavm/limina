# The start order, on the real firmware

**Question.** `[boot] order` is carried out by two things: the worker is given the drives in that
order, and the VM's `efi.vars` gets one boot entry that names `\EFI\BOOT\BOOTAA64.EFI` by its file
alone (`crates/limina/src/vmlib/boot_entry.rs`). That rests on two readings of Cardea's source
that a unit test of limina's side cannot check:

1. Cardea lists file systems in the order the worker attached their drives.
2. Cardea accepts an entry whose path is one file node, and starts that file on the first file
   system that has it.

**Vehicle.** `order.sh <debian arm64 netinst iso>`: a managed VM with a blank 1 GB disk (nothing
to start) and two CD-ROM drives holding copies of one installer ISO. Copy B has one line of its
GRUB menu renamed in place, so the console says which copy started. Four starts from off, each
with another order.

**Result** (2026-12-30, debian-13.8.0-arm64-netinst.iso, Cardea f1dd05c, macOS 26):

| start | `[boot] order` | supervisor log | menu on the console |
|---|---|---|---|
| usual | none | (nothing) | A |
| b-first | b.iso, root, a.iso | the boot entry is now First in efi.vars | **B** |
| a-first | a.iso | (nothing: already first) | A |
| usual-again | none | the boot entry is now Absent in efi.vars | A |

Both readings hold: with B first the firmware started B through limina's entry, and with the
entry gone it is back to the first drive that can start.

**Not checked here.** A disk with an installed system, whose own boot entry stands in `BootOrder`:
that limina's entry before it wins is `run`'s loop over `BootOrder` in
`third_party/cardea/crates/bootmgr/src/lib.rs`, and limina's unit tests of the order it writes.
What shim's fallback does when a disk is started through the entry (it writes the system's entry
first again, and with a TPM resets once) is from reading shim, not from a run: this Mac has no
installed-Fedora image to try it on.
