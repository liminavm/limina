// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! L2: a guest whose disk is on a full volume waits for room, and loses nothing.
//!
//! The data disk is a sparse file on a small APFS volume that something else has nearly filled. The
//! guest writes more than fits. It has to stop there, with no I/O error, and finish the same write
//! once the other file is gone. Before, the first sync that failed for want of space reached the
//! guest as an I/O error and btrfs turned read-only.
//!
//! Gated behind LIMINA_HVF_TESTS; run via `scripts/test-boot.sh`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use limina_test::{Guest, GuestConfig};

/// A mounted APFS volume of its own, gone with the value.
struct Volume {
    dir: PathBuf,
}

impl Volume {
    fn new(mib: u32) -> Self {
        let dir = std::env::temp_dir().join(format!("limina-disk-full-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("mnt")).expect("creating the scratch folder");
        let volume = Volume { dir };
        let image = volume.dir.join("volume.sparseimage");
        run(Command::new("hdiutil")
            .args(["create", "-quiet", "-type", "SPARSE", "-fs", "APFS"])
            .args(["-size", &format!("{mib}m"), "-volname", "limina-disk-full"])
            .arg(&image));
        run(Command::new("hdiutil")
            .args(["attach", "-quiet", "-nobrowse", "-mountpoint"])
            .arg(volume.path())
            .arg(&image));
        volume
    }

    fn path(&self) -> PathBuf {
        self.dir.join("mnt")
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-quiet", "-force"])
            .arg(self.path())
            .status();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn run(cmd: &mut Command) {
    let status = cmd.status().expect("running hdiutil");
    assert!(status.success(), "{cmd:?}: {status}");
}

/// Take `mib` of the volume for real: APFS gives zeros written out their blocks.
fn fill(path: &Path, mib: usize) {
    use std::io::Write;
    let mut f = std::fs::File::create(path).expect("creating the ballast");
    let block = vec![0x5a; 1 << 20];
    for _ in 0..mib {
        f.write_all(&block).expect("writing the ballast");
    }
    f.sync_all().expect("syncing the ballast");
}

#[test]
fn a_guest_waits_for_room_on_a_full_volume() {
    if !limina_test::require_hvf_or_skip("a_guest_waits_for_room_on_a_full_volume") {
        return;
    }
    let volume = Volume::new(1200);
    let disk = volume.path().join("data.raw");
    std::fs::File::create(&disk)
        .and_then(|f| f.set_len(2 << 30))
        .expect("creating the data disk");
    let ballast = volume.path().join("ballast");
    fill(&ballast, 800);

    let cfg = GuestConfig::fedora_from_env()
        .expect("resolving guest config")
        .with_net()
        .with_supervisor_log()
        .with_data_disk_in_place(&disk);
    let mut guest = Guest::boot(&cfg).expect("spawning the limina supervisor");
    guest
        .wait_for_ssh(Duration::from_secs(180))
        .expect("guest did not reach sshd");
    let boot = guest
        .ssh_exec("cat /proc/sys/kernel/random/boot_id")
        .expect("reading the boot id");

    // 600 MiB cannot fit beside the ballast. The checksum is of what the guest meant to write.
    guest
        .ssh_exec_timeout(
            "sudo mkfs.btrfs -q -f /dev/vdb && sudo mount /dev/vdb /mnt \
             && head -c 600M /dev/urandom > /dev/shm/want && sudo chmod 777 /mnt \
             && sudo systemd-run -q --unit=fill sh -c \
                'cp /dev/shm/want /mnt/got && sync -f /mnt/got; echo $? > /dev/shm/rc'",
            Duration::from_secs(60),
        )
        .expect("starting the write");
    guest
        .wait_for_supervisor_log("no room on the Mac", Duration::from_secs(60))
        .expect("the full volume was never noticed");

    let t = Instant::now();
    assert!(
        guest
            .ssh_exec_timeout("true", Duration::from_secs(5))
            .is_err(),
        "the guest still runs {:?} after its disk had no room",
        t.elapsed()
    );
    assert!(
        !guest.supervisor_log().contains("the guest runs on"),
        "the guest was let go without room"
    );

    std::fs::remove_file(&ballast).expect("making room");
    guest
        .wait_for_supervisor_log("the guest runs on", Duration::from_secs(30))
        .expect("the guest did not run on once there was room");
    let rc = guest
        .ssh_poll("cat /dev/shm/rc", Duration::from_secs(60))
        .expect("the write never finished");
    assert_eq!(rc.trim(), "0", "the guest's write failed");

    // From the disk again, not from the guest's page cache.
    guest
        .ssh_exec_timeout(
            "sudo umount /mnt && sudo mount /dev/vdb /mnt && cmp /dev/shm/want /mnt/got \
             && touch /mnt/writable",
            Duration::from_secs(60),
        )
        .expect("what the guest wrote is not what it reads back");
    let kernel = guest
        .ssh_exec(
            "sudo dmesg | grep -iE 'vdb.*error|I/O error|forced readonly|blocked for more'; true",
        )
        .expect("reading the kernel log");
    assert_eq!(kernel.trim(), "", "the guest's kernel saw the full disk");
    assert_eq!(
        guest
            .ssh_exec("cat /proc/sys/kernel/random/boot_id")
            .expect("reading the boot id"),
        boot,
        "the guest rebooted"
    );
    guest
        .shutdown(Duration::from_secs(90))
        .expect("the guest did not shut down");
}
