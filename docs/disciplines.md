# Disciplines

How we fix, test and claim things in limina and in the Rust projects under it (virglrs, Cardea,
janus). `CLAUDE.md` holds the working conventions and the debugging rules; each project's own
`CLAUDE.md` holds the rules of its code. This file is what they share, and what a
[design review](reviews/README.md) checks.

## Fixing

- **Prefer a structural fix.** Ask whether a future call site could still get it wrong. If it can,
  it is a patch.
- **One fact has one owner.** Two values that must agree are one value; everything else derives from
  it or holds a key to it.
- **Bad state does not compile.** Ids, units and coordinate spaces get types of their own. An
  operation valid in one state only takes a value that only that state can produce.
- **Refuse at the trust boundary, assert behind it.** A guest, a disk, a snapshot file or another
  process never takes us down: its input is checked and refused by name. An `assert!` is for a
  mistake of ours.
- **`unsafe` stays in named places**, and each block says which invariant holds and who upholds it.
  Janus has none.
- **After a round of fixes, review the fixes.** Each one is a new design.

## Testing

- **Each behaviour fix has a test, and the test is seen to fail without the fix.** limina's drive the
  shipped binaries wherever the behaviour is theirs.
- **An invariant gets a sabotage entry** (`scripts/sabotage-sweep.py` here, `harness/sabotage/sweep.py`
  in the others): the edit that breaks it, and the witness that must catch it. An entry that survives
  is a hole.
- **Each property gets the cheapest checker that can hold it**: a unit test, an exhaustive walk, a
  Kani proof, a loom model, a fuzz target, Miri, and a boot for what only a machine can show.
  `docs/design/in-crate-checkers.md` says which fits what.
- **Have an oracle.** The virtio, UEFI or TPM specification; the Linux driver on the other side; the C
  renderer, edk2 or swtpm; an older build. Compare output, not opinions.
- **Pixels settle what is on the screen.** A status, a count or an exit code does not.
- **A change is done after `docs/ui-test-plan.md` and the full suite**, in that order.

## Claiming

- **An unrun test is absent, not passing.** Read the skipped list. A plain `cargo test` skips every
  HVF test, a filter that matches nothing passes, and a witness can "fail" without having run.
- **Check that what was measured is what was built**: the right commit, a build that succeeded, the
  right library at the path the process maps, the GPU environment really set.
- **Before believing "no difference", name the result that would have shown one**, and check that the
  tool can show it.
- **A failure without an explanation is reported as unexplained**, with what was tried. A passing
  retry does not explain it.
- **A failure that was there before is still reported**, with the run on the unchanged code that
  shows it.

## Writing

- **Documents and comments say what is true now.** History goes in the commit message.
- **A deliberate difference is recorded** in the project's exceptions list, with the test that pins it.
