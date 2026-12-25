# How long a TPM command holds its vCPU

The TIS device runs each command inside the guest's `tpmGo` write, so the vCPU that sent it stands
still until the command has run and its state is on disk. Any other vCPU that touches a TPM register
meanwhile waits too. This times that call: libkrun's `janus_backend.rs`, compiled in here as it is.

Measured 2026-12-25 on an M1 Max, release build, janus `d70e61d`, libkrun `29b14059`. Milliseconds.

| Command | n | median | p90 | max |
|---|---|---|---|---|
| Create an RSA-2048 key, engine only | 160 | 70-72 | 146-147 | 259 |
| Create an RSA-2048 primary, engine only | 160 | 62-78 | 134-170 | 277 |
| Sign with RSA-2048, engine only | 100 | 2.2 | 2.3 | 2.3 |
| Create, load or sign with P-256 | 100 each | 0.2-0.4 | 0.4 | 0.5 |
| SelfTest, the first | 3 boots | 4.6-7.8 | | 8.4 |
| A command that changes the stored state, disk idle | 240 | 10 | 10-11 | 18 |
| The same, disk busy | 240 | 71-73 | 111-116 | 153 |
| PCR_Extend, PCR_Read, GetRandom, ContextSave, disk idle | 100 each | 0.01 | 0.01 | 0.02 |

Ranges are the medians and p90s of two runs, or of two commands of one kind. "Disk busy" is two
threads writing 4 MiB blocks with a full sync every 32 MiB and one syncing 4 KiB over and over,
1.4 GB/s in all.

- **A captured boot** (`boot.jsonl`, which holds two boots): 270 commands in 43-45 ms with the disk
  idle and 393 ms with it busy. Nearly all of it is the writes of Startup and Shutdown; PCR_Extend
  does not write. 13 commands under swtpm's sessions are refused and not counted.
- **Who creates RSA keys:** in the captured consumers, ssh-tpm-agent, OpenSSL's provider and
  tpm2-pkcs11, when the user asks for such a key; tpm2-pkcs11 also for its storage primary.
  systemd, clevis and the kernel use P-256.
- **RSA-3072**, which janus does not have: the search for its two primes alone, written as janus
  writes it, took 260-310 ms at the median and up to 1.0 s (RSA-2048's: 70-75 ms, up to 253 ms).
- **A debug worker** (what the suite runs) is about ten times slower at RSA: 0.2 to 1.3 s a key.

Not measured: what a guest notices of such a stall, and a disk slower than this Mac's own.

## Reproduce

```
cd spikes/janus-timing
cargo run --release -- <scratch dir on the state file's volume> ../../third_party/janus/tests/corpus 60
```

It writes up to 40 GiB to the scratch directory for the busy arm, and removes it. The last line of
that arm says so if the load ran out before the arm ended; its numbers are then a mix, so lower the
sample count.
