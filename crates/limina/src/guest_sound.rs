// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Short sound steps for a guest without our tools.
//!
//! PipeWire hands sound over in steps of up to 43 ms, and Firefox's idea of what is being heard
//! then runs up to 110 ms ahead for the first seconds of a video (`spikes/av-sync/RESULTS.md`).
//! 21 ms steps take most of that away. The sound device cannot ask for them, so the guest is told
//! through a firmware string its systemd reads (`tmpfiles.extra`, systemd.system-credentials(7)).
//!
//! What it writes is in `/run`, so nothing outlives the boot, and it only lowers PipeWire's own
//! default: a guest whose user or tools chose a value keeps it. A guest without systemd, PipeWire
//! or `pw-metadata` plays sound as before.

use crate::qga::codec::b64_encode;

const DROP_IN_DIR: &str = "/run/systemd/user/pipewire.service.d";

/// 2048 frames is PipeWire's default. `-` and the timeouts keep a failure here from being one of
/// PipeWire's.
const DROP_IN: &str = "\
# Written by limina at each start, for sound that keeps up with video. Gone at shutdown.
[Service]
ExecStartPost=-/bin/sh -c 'timeout 5 pw-metadata -n settings 0 clock.max-quantum | \
grep -q \"value:.2048.\" && timeout 5 pw-metadata -n settings 0 clock.max-quantum 1024'
";

/// The SMBIOS OEM string that has the guest's systemd write [`DROP_IN`] before anyone logs in.
pub fn oem_string() -> String {
    format!(
        "io.systemd.credential.binary:tmpfiles.extra={}",
        b64_encode(tmpfiles().as_bytes())
    )
}

/// The tmpfiles.d(5) lines: `%` and `\` mean something in a line's argument, and it is one line.
fn tmpfiles() -> String {
    let content = DROP_IN
        .replace('%', "%%")
        .replace('\\', "\\\\")
        .replace('\n', "\\n");
    format!(
        "d {DROP_IN_DIR} 0755 root root -\n\
         f {DROP_IN_DIR}/90-limina.conf 0644 root root - {content}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_string_writes_one_file_and_only_in_run() {
        let string = oem_string();
        let encoded = string
            .strip_prefix("io.systemd.credential.binary:tmpfiles.extra=")
            .unwrap();
        let lines = String::from_utf8(crate::qga::codec::b64_decode(encoded).unwrap()).unwrap();
        let lines: Vec<&str> = lines.lines().collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        for line in &lines {
            assert_eq!(line.split(' ').nth(1).unwrap().find("/run/"), Some(0));
        }
        let content = lines[1].splitn(7, ' ').nth(6).unwrap();
        assert_eq!(content.replace("\\n", "\n"), DROP_IN);
    }
}
