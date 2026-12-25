// SPDX-License-Identifier: Apache-2.0

//! How long a vCPU stands still for a TPM command: libkrun's own backend file, compiled in here
//! as it is, timed from the call the device makes on `tpmGo` to its return. See RESULTS.md.
//!
//! usage: janus-timing <scratch dir> <corpus dir> [samples]

#[macro_use]
extern crate log;

use std::collections::BTreeMap;
use std::io::{Seek as _, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

mod tpm;
use tpm::janus_backend::JanusBackend;
use tpm::{Locality, TpmBackend};

const OWNER: u32 = 0x4000_0001;
const NULL: u32 = 0x4000_0007;
const ECC_STORAGE: &str = "0023000b00030472000000060080004300100003001000000000";
const RSA_STORAGE: &str = "0001000b0003007200000006008000430010080000000000";
const RSA_KEY: &str = "0001000b000600720000001000100800000000000000";
const ECC_KEY: &str = "0023000b000600720000001000100003001000000000";

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
}
fn u16_at(b: &[u8], i: usize) -> usize {
    u16::from_be_bytes([b[i], b[i + 1]]).into()
}
fn sized(b: &[u8]) -> Vec<u8> {
    [&(b.len() as u16).to_be_bytes()[..], b].concat()
}
/// A command, authorized by an empty password when `auth`.
fn command(cc: u32, handles: &[u32], auth: bool, params: &[u8]) -> Vec<u8> {
    let mut v = if auth { vec![0x80, 2] } else { vec![0x80, 1] };
    v.extend([0; 4]);
    v.extend(cc.to_be_bytes());
    for h in handles {
        v.extend(h.to_be_bytes());
    }
    if auth {
        v.extend([0, 0, 0, 9, 0x40, 0, 0, 9, 0, 0, 0, 0, 0]);
    }
    v.extend(params);
    let len = v.len() as u32;
    v[2..6].copy_from_slice(&len.to_be_bytes());
    v
}

struct Rig<'a> {
    tpm: JanusBackend,
    file: Option<&'a Path>,
    times: BTreeMap<String, Vec<(Duration, bool)>>,
}

impl Rig<'_> {
    /// Runs one command, records its time under `name`, and whether it replaced the state file.
    fn run(&mut self, name: &str, c: &[u8]) -> Vec<u8> {
        let inode = |f: Option<&Path>| f.map(|p| std::fs::metadata(p).unwrap().ino());
        let before = inode(self.file);
        let at = Instant::now();
        let r = self.tpm.command(Locality::new(0).unwrap(), c);
        let took = at.elapsed();
        self.times
            .entry(name.into())
            .or_default()
            .push((took, inode(self.file) != before));
        r
    }
    fn ok(&mut self, name: &str, c: &[u8]) -> Vec<u8> {
        let r = self.run(name, c);
        assert_eq!(u32_at(&r, 6), 0, "{name}");
        r
    }
    fn flush(&mut self, h: u32) {
        self.ok(
            "FlushContext",
            &command(0x165, &[], false, &h.to_be_bytes()),
        );
    }
    fn primary(&mut self, name: &str, hierarchy: u32, template: &[u8]) -> u32 {
        let p = [&[0, 4, 0, 0, 0, 0][..], &sized(template), &[0; 6]].concat();
        u32_at(&self.ok(name, &command(0x131, &[hierarchy], true, &p)), 10)
    }
    /// Creates a key and loads it.
    fn child(&mut self, kind: &str, parent: u32, template: &str) -> u32 {
        let p = [&[0, 4, 0, 0, 0, 0][..], &sized(&hex(template)), &[0; 6]].concat();
        let r = self.ok(
            &format!("Create {kind}"),
            &command(0x153, &[parent], true, &p),
        );
        let private = 2 + u16_at(&r, 14);
        let public = 2 + u16_at(&r, 14 + private);
        let blobs = &r[14..14 + private + public];
        u32_at(
            &self.ok(
                &format!("Load {kind}"),
                &command(0x157, &[parent], true, blobs),
            ),
            10,
        )
    }
}

fn start(file: Option<&Path>) -> Rig<'_> {
    let mut tpm = match file {
        Some(f) => {
            let _ = std::fs::remove_file(f);
            JanusBackend::with_state_file(f, None).unwrap()
        }
        None => JanusBackend::new(None),
    };
    tpm.init();
    let mut rig = Rig {
        tpm,
        file,
        times: BTreeMap::new(),
    };
    rig.ok("Startup", &command(0x144, &[], false, &[0, 0]));
    rig
}

fn others(rig: &mut Rig, srk: u32, i: usize) {
    rig.ok("PCR_Read", &hex("8001000000140000017e00000001000b03800000"));
    let digest = [&[0, 0, 0, 1, 0, 0x0B][..], &[i as u8; 32]].concat();
    rig.ok("PCR_Extend", &command(0x182, &[16], true, &digest));
    rig.ok("GetRandom", &command(0x17B, &[], false, &[0, 32]));
    let h = rig.primary("CreatePrimary ECC", NULL, &hex(ECC_STORAGE));
    rig.flush(h);
    // A different unique field each time, so different primes: the search is what varies.
    let unique = [&hex(RSA_STORAGE)[..], &sized(&[i as u8 + 1; 256])].concat();
    let h = rig.primary("CreatePrimary RSA", OWNER, &unique);
    rig.flush(h);
    let digest = [
        &sized(&[7; 32])[..],
        &[0, 0x18, 0, 0x0B],
        &hex("8024400000070000"),
    ]
    .concat();
    let key = rig.child("ECC", srk, ECC_KEY);
    rig.ok("Sign ECC", &command(0x15D, &[key], true, &digest));
    rig.flush(key);
    let digest = [
        &sized(&[7; 32])[..],
        &[0, 0x14, 0, 0x0B],
        &hex("8024400000070000"),
    ]
    .concat();
    let key = rig.child("RSA", srk, RSA_KEY);
    rig.ok("Sign RSA", &command(0x15D, &[key], true, &digest));
    let saved = rig.ok("ContextSave RSA", &command(0x162, &[key], false, &[]))[10..].to_vec();
    rig.flush(key);
    let r = rig.ok("ContextLoad RSA", &command(0x161, &[], false, &saved));
    rig.flush(u32_at(&r, 10));
}

/// What consumers ask for, `samples` times over, or only the commands that reach the disk: the
/// others take as long whatever the disk does, and the load would run out while they ran.
fn mix(rig: &mut Rig, samples: usize, only_writes: bool) {
    let srk = rig.primary("CreatePrimary ECC", OWNER, &hex(ECC_STORAGE));
    let mut auth = Vec::new();
    for i in 0..samples {
        if !only_writes {
            others(rig, srk, i);
        }
        // Two commands that must reach the disk: a persistent key made and removed, and an
        // authorization changed there and back.
        let to = 0x8100_0001u32.to_be_bytes();
        rig.ok("EvictControl", &command(0x120, &[OWNER, srk], true, &to));
        rig.ok(
            "EvictControl",
            &command(0x120, &[OWNER, 0x8100_0001], true, &to),
        );
        let new = if auth.is_empty() {
            vec![9u8; 32]
        } else {
            vec![]
        };
        let mut c = vec![0x80, 2, 0, 0, 0, 0, 0, 0, 1, 0x29];
        c.extend(OWNER.to_be_bytes());
        c.extend((9 + auth.len() as u32).to_be_bytes());
        c.extend([0x40, 0, 0, 9, 0, 0, 0]);
        c.extend(sized(&auth));
        c.extend(sized(&new));
        let len = c.len() as u32;
        c[2..6].copy_from_slice(&len.to_be_bytes());
        rig.ok("HierarchyChangeAuth", &c);
        auth = new;
        if !auth.is_empty() {
            c.truncate(18);
            c[14..18].copy_from_slice(&41u32.to_be_bytes());
            c.extend([0x40, 0, 0, 9, 0, 0, 0]);
            c.extend(sized(&auth));
            c.extend([0, 0]);
            let len = c.len() as u32;
            c[2..6].copy_from_slice(&len.to_be_bytes());
            rig.ok("HierarchyChangeAuth", &c);
            auth.clear();
        }
    }
}

/// Every command of a captured boot, as sent. A command under a session of swtpm's is answered
/// with an error, so its time is left out.
fn boot(rig: &mut Rig, corpus: &Path) -> (usize, usize, Duration) {
    let text = std::fs::read_to_string(corpus.join("boot.jsonl")).unwrap();
    let (mut n, mut failed, mut total) = (0, 0, Duration::ZERO);
    for l in text.lines() {
        let v: serde_json::Value = serde_json::from_str(l).unwrap();
        if v["ctrl"] == "init" {
            rig.tpm.init();
        }
        let Some(cc) = v["cc"].as_str() else { continue };
        let r = rig.run(&format!("boot {cc}"), &hex(v["cmd"].as_str().unwrap()));
        let last = rig.times.get_mut(&format!("boot {cc}")).unwrap();
        if u32_at(&r, 6) != 0 {
            last.pop();
            failed += 1;
        } else {
            total += last.last().unwrap().0;
            n += 1;
        }
    }
    (n, failed, total)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn report(arm: &str, rig: &Rig) {
    println!(
        "\n## {arm}\n{:28}{:>5}{:>8}{:>10}{:>10}{:>10}{:>10}",
        "command", "n", "writes", "min", "median", "p90", "max"
    );
    for (name, t) in &rig.times {
        let mut d: Vec<_> = t.iter().map(|x| x.0).collect();
        if d.is_empty() {
            continue;
        }
        d.sort();
        println!(
            "{name:28}{:>5}{:>8}{:>10.3}{:>10.3}{:>10.3}{:>10.3}",
            d.len(),
            t.iter().filter(|x| x.1).count(),
            ms(d[0]),
            ms(d[d.len() / 2]),
            ms(d[d.len() * 9 / 10]),
            ms(d[d.len() - 1])
        );
    }
}

/// A search for a prime of `bytes` bytes as janus makes one (`crypto.rs`, `rsa_prime`), to see
/// what RSA-3072 would cost. Returns the time for the two a key needs.
fn two_primes(bytes: usize) -> Duration {
    use crypto_bigint::BoxedUint;
    use crypto_primes::{Flavor, is_prime};
    let at = Instant::now();
    let mut found = 0;
    let mut b = vec![0u8; bytes];
    while found < 2 {
        getrandom::fill(&mut b).unwrap();
        b[0] |= 0xC0;
        b[bytes - 1] |= 1;
        let small = (3u64..252)
            .step_by(2)
            .any(|m| b.iter().fold(0, |r, x| (r * 256 + u64::from(*x)) % m) == 0);
        if !small {
            let n = BoxedUint::from_be_slice(&b, 8 * bytes as u32).unwrap();
            found += usize::from(is_prime(Flavor::Any, &n));
        }
    }
    at.elapsed()
}

/// Keeps the disk busy: two threads that write 4 MiB at a time and sync every 32 MiB, at most
/// `cap` bytes between them, and one that syncs 4 KiB over and over.
fn busy<R>(dir: &Path, cap: u64, f: impl FnOnce() -> R) -> R {
    let stop = Arc::new(AtomicBool::new(false));
    let written = Arc::new(AtomicU64::new(0));
    let at = Instant::now();
    let threads: Vec<_> = (0..3)
        .map(|i| {
            let (stop, written, path) =
                (stop.clone(), written.clone(), dir.join(format!("load{i}")));
            std::thread::spawn(move || {
                let mut file = std::fs::File::create(&path).unwrap();
                let block = vec![i as u8 + 1; if i == 2 { 4096 } else { 4 << 20 }];
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed) && written.load(Ordering::Relaxed) < cap {
                    file.write_all(&block).unwrap();
                    written.fetch_add(block.len() as u64, Ordering::Relaxed);
                    n += 1;
                    if i == 2 || n % 8 == 0 {
                        file.sync_all().unwrap();
                    }
                    if n % 256 == 0 {
                        file.rewind().unwrap();
                    }
                }
                std::fs::remove_file(&path).unwrap();
            })
        })
        .collect();
    std::thread::sleep(Duration::from_secs(1));
    let r = f();
    let capped = written.load(Ordering::Relaxed) >= cap;
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        t.join().unwrap();
    }
    let gib = written.load(Ordering::Relaxed) as f64 / (1u64 << 30) as f64;
    println!(
        "\n(load: {gib:.1} GiB in {:.1} s{})",
        at.elapsed().as_secs_f64(),
        if capped {
            "; IT RAN OUT before the arm ended"
        } else {
            ""
        }
    );
    r
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (dir, corpus) = (Path::new(&args[1]), Path::new(&args[2]));
    let samples: usize = args.get(3).map_or(40, |s| s.parse().unwrap());
    std::fs::create_dir_all(dir).unwrap();
    let state = dir.join("tpm.state");
    println!(
        "times in ms; {} build",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
    );
    for (arm, file, load) in [
        ("engine only (no state file)", None, false),
        ("state file, disk idle", Some(state.as_path()), false),
        ("state file, disk busy", Some(state.as_path()), true),
    ] {
        let go = || {
            let mut rig = start(file);
            mix(&mut rig, samples, load);
            report(arm, &rig);
            let mut rig = start(file);
            let (n, failed, total) = boot(&mut rig, corpus);
            report(&format!("{arm}: a captured boot"), &rig);
            println!(
                "boot.jsonl (two boots): {n} commands in {:.1} ms, {failed} refused and not counted",
                ms(total)
            );
        };
        if load { busy(dir, 40 << 30, go) } else { go() }
    }
    for bytes in [128, 192] {
        let mut d: Vec<_> = (0..samples).map(|_| two_primes(bytes)).collect();
        d.sort();
        println!(
            "two primes for RSA-{}: median {:.0}, p90 {:.0}, max {:.0}",
            bytes * 16,
            ms(d[samples / 2]),
            ms(d[samples * 9 / 10]),
            ms(d[samples - 1])
        );
    }
    std::fs::remove_file(&state).unwrap();
}
