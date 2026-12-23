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
  in edk2's emulated-NV authenticated-variable format (`third_party/cardea/crates/varstore`). It
  formats a range that is erased or blank. A range that holds anything else and does not parse is
  left untouched: that boot keeps its variables in RAM, and only the serial line says so. Without
  the node, variables stay in RAM.

Every variable write lands in the file through the page cache. An update is crash-safe in edk2's
order, so a worker crash in the middle of one leaves the old value or the new one. Two cases are
not covered: reclaim (and the fallback that reuses the old record's space when the store is full)
is not crash-safe, and a host power loss sees only what writeback reached the file, in no promised
order. Today a lost store costs a fallback boot; once Secure Boot keys live there, it would lose
them. Whether the store gets an atomic commit, and in what layout, is an open decision, due before
Secure Boot (`docs/hardening-backlog.md`, "UEFI variable writes are crash-safe except reclaim").

A store whose header is damaged stays damaged: nothing repairs or resets it, so every later boot
runs on RAM variables too, and with a TPM that would be the reset loop described above. A notice the
user can see and a reset are owed (`docs/hardening-backlog.md`, "A store Cardea cannot parse
leaves the VM on RAM variables for good").

## Policy

- A managed VM keeps its variables in the bundle's `efi.vars`, beside `tpm.state`.
- An ad-hoc run (`limina --firmware …`) keeps them in RAM unless `--efi-vars <file>` names a
  store. With a TPM it gets a temporary store that lasts as long as its supervisor runs, reboots
  included, and is removed when the supervisor exits, so the first boot's fallback reset isn't a
  loop.
- A snapshot carries the store like RAM (it lies below the SHM window), and a restore rolls it
  back to its contents at snapshot time. That's what the restored guest's `efivarfs` view
  expects.
- A new store means one fallback boot: fallback records the entry and resets (with a TPM), and
  every later boot goes straight to it. PCR 4 is the same on every boot after that first one.
