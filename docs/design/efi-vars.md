# Persistent UEFI variables

## Why

Without a store, our firmware (Cardea) keeps UEFI variables in RAM, so every boot starts
with none. A stock Fedora disk then always boots from the removable path: shim finds no Fedora
boot entry and runs `fallback.efi` to recreate it. With a TPM present, fallback then resets so the
PCRs reflect a boot that did not go through fallback (shim `fallback.c`,
`fallback_should_prefer_reset`; it skips the reset only when `FB_NO_REBOOT` is set). Volatile
variables turn that into a reset loop. Persistent variables also make boot-order changes made
inside the guest stick, and Secure Boot will need them for enrolled keys.

## Mechanism: a file mapped as the store

- **libkrun** maps a file `MAP_SHARED` into guest memory at `EFI_VARS_START` (`0x0400_0000`,
  256 KiB, between the firmware and RAM) and describes it with a `libkrun,efi-variable-store`
  device-tree node (`VmResources::efi_vars`). A missing or empty file is created at the store's
  size. A file of any other size is refused, never truncated.
- **Cardea** finds the node, adds the range to the memory map as write-back runtime-services memory
  so the OS keeps it and `SetVariable()` reaches it at runtime, and keeps the store in place there,
  in edk2's emulated-NV authenticated-variable format (`third_party/cardea/crates/varstore`). The
  store is the first 128 KiB, which its `Size` field says; the second half is where a compaction is
  built. Cardea formats a range that is erased or blank, and moves a store that fills the whole
  range into its first half when the live variables fit there. A range that holds anything else and
  does not parse is left untouched: that boot keeps its variables in RAM, and only the serial line
  says so. Without the node, variables stay in RAM.

Every variable write lands in the file through the page cache. An update is crash-safe in edk2's
order, so a worker crash in the middle of one leaves the old value or the new one. So is a
compaction: it is built in the second half, sealed with a checksum, then copied over the first, and
the next boot finishes one that was cut short. The live store is always the first half, so a
firmware that knows nothing of the second opens the current store. Not covered: a store too full to
move into half the range compacts in place, and a host power loss sees only what writeback reached
the file, in no promised order (`docs/hardening-backlog.md`, "UEFI variable writes are only as
ordered as writeback").

A store whose header is damaged stays damaged: nothing repairs or resets it, so every later boot
runs on RAM variables too, and with a TPM that would be the reset loop described above. A notice the
user can see and a reset are owed (`docs/hardening-backlog.md`, "A store Cardea cannot parse
leaves the VM on RAM variables for good").

## Names the firmware owns

`SecureBoot`, `SetupMode`, `AuditMode`, `DeployedMode`, `SignatureSupport`, `VendorKeys` and the
`*Default` key variables are the firmware's to say: a caller's write or delete is
`EFI_WRITE_PROTECTED`, and a record of one in the store is removed at boot. `PK`, `KEK`, `db`, `dbx`
and `dbt` take only authenticated writes, which are `EFI_UNSUPPORTED` until there is Secure Boot.
The firmware measures these into PCR 7 (`third_party/cardea/crates/varstore/src/policy.rs`).

## Policy

- A managed VM keeps its variables in the bundle's `efi.vars`, beside `tpm.state`.
- An ad-hoc run (`limina --firmware …`) keeps them in RAM unless `--efi-vars <file>` names a
  store. With a TPM it gets a temporary store that lasts as long as its supervisor runs, reboots
  included, and is removed when the supervisor exits, so the first boot's fallback reset isn't a
  loop.
- A snapshot carries the store like RAM (it lies below the SHM window), and a restore rolls it
  back to its contents at snapshot time. That's what the restored guest's `efivarfs` view
  expects.
- A VM whose drives start in another order than the usual one (`[boot] order`) has one boot entry
  of limina's in its store, "limina: the drives in order", which names the default loader by its
  file alone, so Cardea starts the first drive that has one, in the order the worker attached
  them. limina writes it, and its place in `BootOrder`, into the file at each start from off,
  before the worker maps it, and takes it out again when the order is the usual one
  (`crates/limina/src/vmlib/boot_entry.rs`). It never touches another entry, and it leaves alone
  a store Cardea would not open.
- A new store means one fallback boot: fallback records the entry and resets (with a TPM), and
  every later boot goes straight to it. PCR 4 is the same on every boot after that first one.
