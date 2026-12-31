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

**On an installed system** (review of liminavm/limina#37, by its reviewer): an installed Fedora
started through limina's entry, with and without a TPM. shim's fallback wrote Fedora's own entry
first again and went on to start it; five starts with a TPM showed no reset. From that review
too: the entry is now first whenever the order is not the usual one. It used to go last while
the first disk still led, and then an installed system on a later disk started, through its own
entry, before a CD-ROM put ahead of it.
