# vTPM: a TPM 2.0 device backed by our own Rust TPM

Status: **built, P0 to P4** (§Phases) · Parts: the TPM 2.0 engine janus (ours outright, like
virglrs), a TIS device and its janus backend in the libkrun fork, TPM2 support in Cardea
(`third_party/cardea/crates/tpm`, `firmware/src/tcg.rs`), and the limina-side state
file and VM setting.

## What it buys, and what it does not

A vTPM's guarantees are exactly as strong as wherever its state lives on the host. Anyone who
can run the VM as the host user can use it, so it adds nothing against a compromised host
account. Confidentiality at rest stays with FileVault, as `docs/roadmap.md` already says. What
it adds is **binding** (a secret sealed to it is useless in a copied, backed-up or shared `.raw`
without the TPM state), **per-VM identity**, and the **stock TPM ecosystem**:

1. **LUKS2 unlocked by the TPM** (`systemd-cryptenroll --tpm2-device=auto`): the crypto tier
   the roadmap left out for want of a substrate.
2. **TPM-sealed credentials** (`systemd-creds encrypt --with-key=tpm2`,
   `LoadCredentialEncrypted=`), alongside the SMBIOS credentials we already deliver.
3. **Keys that cannot leave the TPM**: `ssh-tpm-agent`, `tpm2-pkcs11`, commit signing, clevis.
4. **Measured boot and PCR policy**, from TPM2 support in our firmware.
5. **A stock-tier feature.** Fedora's kernel and userspace already carry the driver and the
   tools, so the device works with no limina guest component. A kernel without `tpm_tis`
   (Debian's arm64) still boots, but systemd waits 90 s for the TPM the firmware reported; see
   `docs/hardening-backlog.md` §TPM.

Session-keyring auto-unlock is **not** in scope here. When it comes, it goes through
`limina-agent-session` over vsock with the password in the macOS Keychain: the secret never
touches the guest disk, and the host can gate it on Touch ID or refuse a clone.

## Decisions

- **Our own TPM engine in Rust**, not libtpms, swtpm or the TCG reference code. Those stay
  available as **test oracles only**, never shipped. No Rust TPM engine exists to build on:
  `tpm-rs` is a client, and OpenVMM wraps Microsoft's C reference code.
- **The engine implements what our consumers send**, not the whole Library specification. The
  command set is measured in P0 from the real consumers (items 1–4 above and the firmware), and
  grows when a consumer needs more. An unimplemented command answers `TPM_RC_COMMAND_CODE`, which
  every client already handles.
- **Plain per-VM state file in v1.** Wrapping it with a Secure Enclave key is a later option. It
  would make the state unusable on another Mac, so a Time Machine restore onto a new machine
  would lose every sealed secret; that has to be the user's choice.
- **A clone keeps the TPM identity.** The control center's Settings window resets it (deleting
  `tpm.state`, so a fresh seed is made on the next start), behind a confirmation that spells out
  that it invalidates every secret sealed in that guest. The deletion rides the sheet's Save, so
  Cancel discards it, and it is locked while the VM is suspended (the TPM then lives in the
  snapshot).
- **Suspend/resume carries the whole TPM** in the snapshot: running, with its PCRs, loaded
  objects and sessions (`Janus::snapshot`, a v11 section of the snapshot head). The guest sends
  `TPM2_Shutdown(STATE)` on the way down and, with no firmware run on the way up, no Startup,
  so a TPM rebuilt from the state file would be one that never started. The snapshot's NV
  replaces the state file on restore, so the TPM rolls back with the RAM. That includes the
  dictionary-attack counter: restoring a snapshot forgets the failures since it was taken, which
  gives nothing to anyone who does not already hold the host's files. Snapshots and state files name
  their format, and janus reads every version it ever wrote (its `tests/formats/` holds files of
  each), so a machine suspended by one build resumes under a later one. A VM without a TPM refuses
  to resume a snapshot taken with one, and keeps it. The snapshot file is owner-only, like the
  state file.
- **Firmware work is in scope**, so measured boot is part of the deliverable, not a follow-up.
- **The engine is `janus`**, `MIT OR Apache-2.0`, its own repository under liminavm. It is not
  published: the name is taken on crates.io.
- **RSA uses RustCrypto's `rsa` 0.10** as it stands. Its timing advisory (RUSTSEC-2023-0071,
  "Marvin") is unpatched and accepted knowingly; ssh-tpm-agent's raw `RSA_Decrypt` is the exposed
  operation. RSA is one module that nothing else depends on, so replacing it stays local, and the
  advisory is re-checked before each release.
- **One PCR bank, SHA-256.** The persisted state records the PCR values and no allocation: its
  format implies one SHA-256 bank. How a further bank is allocated and persisted is an open
  decision, to be made with the SHA-384 work.
- **Every TPM carries an EK certificate from a per-install limina CA**, as a manufactured TPM
  does: systemd-tpm2-setup (systemd 262 on) persists an endorsement key only when a certificate
  in the TPM certifies it. janus provides the mechanism: the public key of template H-2 (ECC
  P-256) in the endorsement hierarchy, and a platform-created, write-locked NV index at
  `0x01C00014` holding the DER (`Janus::provision_ek_certificate`). Issuing it is limina's
  (`crates/limina-vmm/src/tpm_ek.rs`): one P-256 CA per install, made by the first TPM that
  needs it, in `~/Library/Application Support/Limina/tpm-ek-ca` (`$LIMINA_TPM_EK_CA_DIR`
  overrides it), so every VM on a Mac chains to one root an attestation verifier could pin. A
  TPM without the certificate, an existing one included, gets it when its worker starts; the
  endorsement seed is unchanged, so nothing sealed is lost. A CA that cannot be read leaves the
  TPM without a certificate, with a warning.

## Architecture

```
guest tpm_tis driver ──MMIO──▶ libkrun TIS device ──▶ Backend trait ──▶ janus
                                (fork, `limina`)      (command →          (own repo,
                                 DT: tcg,tpm-tis-mmio  response)           #![forbid(unsafe_code)])
                                 ACPI: MSFT0101               │
                                          limina: per-VM state file, vm.toml setting, snapshot
```

- **Device: TIS over MMIO.** The device-tree machine describes it as `tcg,tpm-tis-mmio`, the same
  as QEMU's `virt` machine. The ACPI machine, the default, describes it as `MSFT0101` with a TPM2
  table naming the TIS start method (`build_tpm2` in libkrun's `devices/src/acpi.rs`). Fedora's
  `tpm_tis` driver binds either without help. A CRB interface is not built; it is the route for
  Debian guests (`docs/hardening-backlog.md` §TPM). The device is mechanism only: register file,
  localities, FIFO, and one call into the backend per command. It is the upstreamable half.
- **Engine: `janus`, a crate of its own**, an optional path dependency of libkrun's `krun-devices`
  (`tpm` feature), pinned by `third_party/manifest.toml`. It knows nothing about TIS, libkrun or
  files: bytes in, bytes out, plus an explicit state value the caller persists. Randomness and
  time are injected, so a test can replay a command stream deterministically.
- **Storing the state** is the backend's job (libkrun's `devices/src/tpm/janus_backend.rs`). It
  writes a changed state (owner-only sibling file, sync, rename, directory sync) before it answers
  the command. A command whose change cannot be stored is undone and answered
  `TPM_RC_NV_UNAVAILABLE`. Startup, PCR extends and events, self-tests, commands that failed and
  commands that changed nothing stand. A failed command keeps its effect so that a full disk does
  not reset the count of failed authorizations. A resume that cannot store the state returns the
  error and leaves the TPM and its file as they were.
- **Firmware.** Cardea speaks the MMIO TIS interface (no CRB, no SPI), serves
  `EFI_TCG2_PROTOCOL` and hands the TCG2 event log to Linux (`crates/tpm`, `firmware/src/tcg.rs`).
  It extends every active bank it can hash (SHA-256 among them): the platform into PCR 0 (the
  firmware's digest there is the SHA-256 of `efi.fd`, whatever the machine's shape), the
  boot disk's GPT into PCR 5, the Secure Boot policy into PCR 7, and every image it loads into
  PCR 4. A TPM needs persistent UEFI variables (`docs/design/efi-vars.md`): with a TPM present,
  shim's fallback resets after recreating the boot entry, and volatile variables make that a loop.
  A managed VM keeps them in the bundle's `efi.vars`. An ad-hoc run with a TPM keeps them in a
  temporary store for as long as its supervisor runs, unless `--efi-vars <file>` names one.
- **limina** owns policy: whether a VM has a TPM, where its state file lives (beside the VM's
  disks), snapshot inclusion, the EK CA and the reset action.

Stock Fedora boots through GRUB, not a UKI, and our firmware has no Secure Boot. PCR policy is
therefore weaker on the stock tier than with systemd-pcrlock and a measured UKI (our journals
show those units skipping on `ConditionSecurity=measured-uki`). Sealing without a PCR policy, or
to the stable PCRs, still works, and covers items 1–3.

## The Rust discipline, from the first commit

The rules are virglrs's (`third_party/virglrs/CLAUDE.md`), and janus states them for itself
(`third_party/janus/CLAUDE.md`). What they mean for a TPM:

- **No unsafe at all.** The engine is `#![forbid(unsafe_code)]`; it has no FFI, no guest memory
  and no threads, so it never needs any.
- **Bad state is unrepresentable.** TPM 2.0 is a soup of `u32`s in the same way virgl is:
  - A `TPM_HANDLE` encodes its class in the top byte. Each interface type is a function from the
    raw `u32` to a type that can only hold what that interface accepts (`HierarchyAuth`,
    `PcrOrNull`, `ObjectHandle`, `EntityHandle`, `ContextHandle`, `AuthSessionHandle`). Most of
    their variants still carry the raw `u32`.
  - **Authorization is a token, and the only way to what it protects.** Only the session layer
    mints an `Authorized<_>`, after the HMAC or policy has been verified. An object's private part,
    an NV index's data, a running sequence, the definition of an index and the lockout's settings
    are reached only with the token for that entity, and for NV for that use, so a handler that
    forgot the check does not compile. The one use of a private key without one is the salt of
    `TPM2_StartAuthSession`, for which the specification asks no authorization. How many handles
    each command authorizes is held to a list written from the specification.
  - **HMAC and policy sessions are distinct types.** A trial session is a policy session with a
    flag, refused for authorization by a runtime check, and policy commands look their session up
    by its raw handle.
  - **Lifecycle is a typestate.** Before `TPM2_Startup` only `Startup` is accepted;
    `Tpm<Initialized>` and `Tpm<Running>` are different types, and a self-test failure is a
    third (`Failure` mode answers only `GetTestResult` and `GetCapability`).
  - **Secrets are their own types.** Sensitive areas, seeds and session keys zeroize on drop,
    have no `Debug`, no `Clone`, and compare in constant time.
  - **Two values that must agree are one value.** An object's name is derived from its public
    area, never stored beside it; a `TPM2B` size and its buffer are one slice from the
    unmarshal boundary onward.
- **The trust boundary is the command buffer.** No byte sequence a guest sends may panic the
  worker. Malformed input answers the TPM response code the specification assigns; an `assert!`
  fires only on a violated engine invariant behind that boundary.
- **No global state.** The engine is a value the device owns.
- **Marshalling is generated where the structure is regular.** Declarative macros
  (`wire_struct!`, `wire_union!` and their relatives in `src/marshal.rs`) emit the marshal and
  unmarshal code from one description, so those types cannot drift. A marshalling bug in them is
  fixed in the macro.

## Verification, from the first commit

Each tool goes where `docs/design/in-crate-checkers.md` says it fits, and **every gate is armed
by a sabotage entry** (janus's `harness/sabotage/sweep.py`) that breaks the property and watches it
fail. An entry lands with its witness.

- **Kani**, on fixed-shape code with wide data: the wire reader and framing, handle
  classification for every `u32`, response-code assembly, NV offset/size bounds, saved-context
  handles, and in libkrun the TIS register decoder. Planned: `TPMS_PCR_SELECTION` bitmap parsing
  and the size arithmetic of KDFa/KDFe and parameter encryption.
- **Exhaustive enumeration**, for state machines with small domains: Startup/Shutdown(CLEAR|STATE)
  sequences and the dictionary-attack lockout counter (janus's `tests/every_sequence.rs`), and the
  TIS locality and command/response state machine (libkrun's `devices/src/tpm/tis.rs`). Planned:
  the session table, the transient object slots, NV index define/write/lock/undefine.
- **cargo-fuzz**: whole commands and command sequences into a running engine, and the state and
  snapshot decoders (janus's `fuzz/` workspace); TIS MMIO access sequences (libkrun's `tpm_tis`
  target). Corpora are seeded from the guest captures. Planned: a marshal round trip per type.
- **Miri** over janus's unit and command tests. The session, replay and exhaustive-walk suites
  stay out; Miri cannot finish generating RSA keys.
- **Differential testing** against captured answers of swtpm (libtpms): janus replays the guest
  command streams (`tests/replay.rs`) up to the first command an HMAC or policy session protects,
  and `tests/sessions.rs`, a client written from the specification, takes over from there. Where
  randomness enters, the comparison is structural. Planned: a live comparison that drives the TCG
  reference TPM and libtpms with the same stream.
- **The consumers themselves**, as L2 tests on the HVF suite (`crates/limina-test/tests/l2_tpm.rs`):
  the kernel binds the device; `systemd-cryptenroll` enrolls and the volume unlocks after a
  reboot; `systemd-creds` and clevis seal and unseal; `ssh-tpm-agent`, `tpm2-pkcs11` and the tpm2
  OpenSSL provider sign; the firmware event log replays (`tpm2_eventlog`) to the PCR values the TPM
  reports, which is a real oracle for item 4. Planned: the `tpm2-tools` and `tpm2-pkcs11` test
  suites, to the extent of the implemented command set.

## Phases

- **P0, guest-side premise check (spike). Done.** Homebrew QEMU with `swtpm` booted a clone of the
  F44 stock image with ACPI off, the device-tree path ours will use. Every consumer works, the
  firmware event log replays to the reported PCRs, and the corpus is in
  `spikes/vtpm-p0/corpus/`. **The measured command set is 32 commands** (`spikes/vtpm-p0/summary.md`):
  Startup, Shutdown, SelfTest, GetCapability, GetRandom, TestParms, ECC_Parameters, ReadClock,
  PCR_Read, PCR_Extend, CreatePrimary, Create, Load, ReadPublic, EvictControl, Unseal, Sign,
  RSA_Decrypt, Hash, HashSequenceStart, SequenceUpdate, SequenceComplete, StartAuthSession,
  PolicyPCR, PolicyAuthValue, PolicyGetDigest, ContextSave, ContextLoad, FlushContext,
  NV_DefineSpace, NV_Extend, HierarchyChangeAuth. Algorithms: SHA-256 names, ECC P-256 (ECDSA,
  and ECDH for every salted session), RSA 2048, KEYEDHASH sealing, AES-128-CFB parameter
  encryption. The error answers clients depend on (`TPM_RC_INITIALIZE` to a repeated Startup,
  `TPM_RC_REFERENCE_H0` to the kernel's stale ContextSave, `TPM_RC_VALUE` to an unsupported
  `TestParms`) are part of the set. Signed PCR policies (PolicyAuthorize) and Import join it
  with measured UKIs. The
  engine implements these and more that its consumers send (janus's `README.md` lists them).
- **P1, the engine. Done.** Crate, marshalling macros, typestate core, sessions and authorization,
  and the corpus's commands, checked as §Verification describes.
- **P2, the device. Done.** libkrun TIS device, device-tree node and ACPI description, backend
  trait, limina setting and state file. A stock F44 guest under limina runs every consumer.
- **P3, firmware. Done.** Cardea's TCG2 measured boot and the event log. The event log replays to
  the reported PCRs, and a PCR-7-bound LUKS volume unlocks after a reboot.
- **P4, snapshot. Done.** TPM state in suspend/resume: a restored guest finds its PCRs, its loaded
  key and its saved session, and unseals a secret sealed to them.
- **Later:** Secure Enclave wrapping as an option.
- **Later, larger algorithms.** The engine implements RSA-2048 and ECC P-256 only, which is every
  key the P0 consumers create; `TPM2_TestParms` refuses the rest, so `tpm2-pkcs11` (the one
  client that probes widely) offers only those, and an explicit request for a larger key fails
  at creation. Two additions, in this order: RSA-3072 (larger bounds and slower prime
  generation, which costs most in primaries, re-derived on every creation); then P-384 with
  SHA-384, which brings a second hash into names, sessions, tickets and signing (still one PCR
  bank, SHA-256). Not planned: RSA-1024, P-192, P-224, RSA-4096 (which swtpm refuses too).

## Open questions

Open: how a SHA-384 PCR bank is allocated and persisted, the first step of adding SHA-384.
Settled:

- **Commands run on the vCPU that sends them** until RSA-3072 arrives. An RSA-2048 key holds it for
  70 ms at the median and 0.3 s at most, a state write for 10 ms, or up to 150 ms on a busy disk
  (`spikes/janus-timing`); an RSA-3072 key would take up to a second, and brings the move to a
  thread with it.

- **The `tss` group.** `/dev/tpmrm0` is `root:tss 0660`, so a user-level consumer (ssh-tpm-agent,
  tpm2-pkcs11, clevis as a user) needs the group. No limina image adds anyone to it, on either
  tier: it is the user's choice, as on any Fedora machine with a TPM. root's consumers
  (systemd-cryptenroll, systemd-creds) do not need it. The L2 test adds it in its own clone.
- **Where the state lives.** A managed VM with `[hardware] tpm = true` keeps it in the bundle's
  `tpm.state`. An ad-hoc `--tpm` stays in memory for one run unless `--tpm-state <file>` names
  one, so tests and pokes are throwaway by default.
