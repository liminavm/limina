# What a suspend and a resume cost in host memory

A VM's `phys_footprint` is what the control center shows as memory held, and what macOS counts
against the machine. Suspending and resuming must not take it far above the VM's maximum.

`cycle.sh <bundle> <out>` boots a VM, fills its RAM with random data, suspends and resumes it, and
prints each phase's peak and whether a file the guest kept in RAM came back the same.

Measured 2026-12-23 on macOS 27.0.1 (M1 Max), a debug build, a 6144 MiB VM of the enhanced Fedora
image with a GNOME session on the Metal transport (675 MB of GPU state): suspend peaks at 6654 MiB,
resume at 6261 MiB. What is above the maximum is the GPU state, held twice while it is captured or
replayed, and the process itself.

## Rules it rests on

- **A large heap block never leaves the footprint.** macOS's allocator keeps freed large blocks and
  their pages stay charged; `malloc_zone_pressure_relief` frees none of them. A buffer that can be
  tens of MB or more must be a mapping of its own (libkrun's `utils::map_buf::MapBuf`), and be one
  buffer: every copy on the way counts.
- **Reading guest RAM allocates it.** A page the guest never touched becomes resident when the
  snapshot writer reads it, or the restore writes zeros into it. `mincore` tells such a page from
  one that was compressed or swapped out: the first has neither `MINCORE_INCORE` nor
  `MINCORE_PAGED_OUT`. `untouched-pages.c` checks it on memory allocated as guest RAM is, under
  real memory pressure (it takes memory until macOS compresses; 9137 of 32768 pages went out, none
  misreported, contents intact).
