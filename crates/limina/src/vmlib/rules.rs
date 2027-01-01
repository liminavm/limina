// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! What a suspended session has to say about each setting of `vm.toml`.
//!
//! One table, read by everything that has to know: Settings, which leaves alone what the session
//! was saved with, the record a suspend leaves ([`held`]), and the checks before a start, which name
//! a setting that no longer fits it ([`changed`]). A key without a rule fails the tests here.

use std::collections::BTreeMap;

use toml::{Table, Value};

use super::schema::VmConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// The guest is not touched by it: it can change at any time.
    Free,
    /// The guest goes on with the one it was saved with, or would see it change under it. It does
    /// not stop a resume, and Settings leaves it alone until the machine is shut down.
    Kept,
    /// It decides the devices the guest gets, or what they offer: the worker refuses to resume with
    /// another. In words, for whoever has to change it back.
    Held(&'static str),
    /// Held, but which changes matter is a question of its own (`preflight::check_suspended`).
    Checked,
}

use Rule::{Checked, Free, Held, Kept};

/// By key, without the index of a list's entry.
const RULES: &[(&str, Rule)] = &[
    ("config_version", Free),
    ("identity.name", Free),
    ("identity.uuid", Free),
    ("identity.created", Free),
    ("identity.colour", Free),
    ("hardware.cpus", Held("the number of virtual CPUs")),
    ("hardware.reclaim", Free),
    ("hardware.cpu_reclaim", Free),
    ("hardware.memory", Held("the memory")),
    ("hardware.battery", Held("the battery")),
    ("hardware.snd", Held("the sound device")),
    ("hardware.mic", Held("the microphone")),
    ("hardware.snd_short_steps", Kept),
    ("hardware.usb", Held("the USB controller")),
    // Gadgets on the controller: the guest sees one unplugged.
    ("hardware.fingerprint", Kept),
    ("hardware.fido", Kept),
    ("hardware.tpm", Held("the TPM")),
    ("hardware.input", Held("the input devices")),
    (
        "hardware.balloon_deflate_on_oom",
        Held("the memory balloon's settings"),
    ),
    ("hardware.ipa_granule", Checked),
    ("hardware.nested_virt", Kept),
    ("hardware.machine", Kept),
    ("hardware.serial_console", Kept),
    ("disk.path", Checked),
    ("disk.ro", Checked),
    ("disk.format", Checked),
    ("cdrom.path", Held("the CD-ROMs")),
    ("network.mode", Kept),
    ("network.mac", Held("the network device")),
    ("network.ssh_port", Free),
    ("network.uplink", Kept),
    ("network_off.mode", Kept),
    ("network_off.mac", Kept),
    ("network_off.ssh_port", Kept),
    ("network_off.uplink", Kept),
    ("share.name", Held("the shared folders")),
    ("share.path", Held("the shared folders")),
    ("share.ro", Held("the shared folders")),
    ("boot.firmware", Free),
    ("boot.order", Held("the order the drives start in")),
    ("boot.logo", Free),
    ("display.window", Held("whether it has a window")),
    ("display.gpu", Held("the graphics device")),
    ("display.resolution", Kept),
    ("display.on_window_close", Free),
    ("display.hidpi", Kept),
    ("display.notch", Kept),
    ("display.edge-resistance", Kept),
    ("display.metal_transport", Kept),
    // Turned off, a resumed guest's frames fail (`supervisor::video_encode_for_spawn`); turned on,
    // the guest is told at its next start.
    ("display.video_encode", Free),
    ("input.normalize_modifiers", Free),
    ("power.on_host_sleep", Free),
];

fn rule(key: &str) -> Option<Rule> {
    RULES.iter().find(|(k, _)| *k == key).map(|(_, r)| *r)
}

/// Whether Settings may change `key` on a machine that is not running.
pub fn may_change(key: &str, suspended: bool) -> bool {
    !suspended || rule(key) == Some(Free)
}

/// `new`, but for what a suspended session was saved with: that stays as in `base`.
pub fn keep(base: &VmConfig, new: &VmConfig) -> anyhow::Result<VmConfig> {
    let (base, new) = (Table::try_from(base)?, Table::try_from(new)?);
    Ok(keep_table("", &base, &new).try_into()?)
}

fn keep_table(at: &str, base: &Table, new: &Table) -> Table {
    let mut out = Table::new();
    let keys: std::collections::BTreeSet<&String> = base.keys().chain(new.keys()).collect();
    for key in keys {
        let path = join(at, key);
        let empty = Value::Table(Table::new());
        let value = match (base.get(key), new.get(key)) {
            (was @ (Some(Value::Table(_)) | None), now @ (Some(Value::Table(_)) | None)) => {
                let (Value::Table(was), Value::Table(now)) =
                    (was.unwrap_or(&empty), now.unwrap_or(&empty))
                else {
                    unreachable!("both are tables");
                };
                let kept = keep_table(&path, was, now);
                (!kept.is_empty()).then_some(Value::Table(kept))
            }
            // An entry that comes or goes is a device that does.
            (Some(Value::Array(was)), Some(Value::Array(now))) if was.len() == now.len() => {
                Some(Value::Array(
                    was.iter()
                        .zip(now)
                        .map(|pair| match pair {
                            (Value::Table(was), Value::Table(now)) => {
                                Value::Table(keep_table(&path, was, now))
                            }
                            (was, _) => was.clone(),
                        })
                        .collect(),
                ))
            }
            (was, now) => if rule(&path) == Some(Free) { now } else { was }.cloned(),
        };
        if let Some(value) = value {
            out.insert(key.clone(), value);
        }
    }
    out
}

/// The held settings a machine is started with, for the record of a suspend.
pub fn held(cfg: &VmConfig) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Ok(table) = Table::try_from(cfg) {
        walk("", "", &table, &mut |key, at, value| {
            if matches!(rule(key), Some(Held(_))) {
                let said = value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_string);
                out.insert(at.to_string(), said);
            }
        });
    }
    // What the guest gets, where that is not what the file says.
    let mut is = |key: &str, value: bool| out.insert(key.to_string(), value.to_string());
    is("hardware.input", cfg.hardware.input || cfg.display.window);
    is("hardware.mic", cfg.hardware.mic && cfg.hardware.snd);
    if let Ok(mib) = cfg.hardware.memory.max_mib() {
        out.insert("hardware.memory".into(), format!("{mib} MB"));
    }
    // The order the drives start in, as it comes out and not as the list that gives it: no list
    // is the usual order, and a list may spell that out or name a drive that is not there.
    out.insert("boot.order".into(), super::start_order::held(cfg));
    out
}

/// The held settings that are not as they were, in words, and how they differ. Each once.
pub fn changed(was: &BTreeMap<String, String>, cfg: &VmConfig) -> Vec<String> {
    let now = held(cfg);
    // A record from before the order was held is of a machine in the usual one: there was no
    // other. Without this, an order written under such a session would pass as "not held yet".
    let mut was = was.clone();
    was.entry("boot.order".into())
        .or_insert_with(|| super::start_order::USUAL.to_string());
    let was = &was;
    let keys: std::collections::BTreeSet<&String> = was.keys().chain(now.keys()).collect();
    let mut out: Vec<String> = Vec::new();
    for at in keys {
        let (a, b) = (was.get(at), now.get(at));
        if a == b {
            continue;
        }
        let key = without_indices(at);
        // A key an older record has and this build does not hold any more says nothing.
        let Some(Held(name)) = rule(&key) else {
            continue;
        };
        // Nor does one that was not held yet when the record was written. One of a list's entry is
        // an entry that has been added.
        if a.is_none() && key == *at {
            continue;
        }
        if out.iter().any(|how| how.starts_with(name)) {
            continue;
        }
        let shown = |v: Option<&String>| match v.map(String::as_str) {
            None => "none".to_string(),
            Some("true") => "on".to_string(),
            Some("false") => "off".to_string(),
            Some(v) => v.to_string(),
        };
        out.push(format!("{name} (was {}, now {})", shown(a), shown(b)));
    }
    out
}

/// Every value under `table`, with its key and its place: `share.path`, `share.0.path`.
fn walk(key: &str, at: &str, table: &Table, each: &mut impl FnMut(&str, &str, &Value)) {
    for (k, value) in table {
        let (key, at) = (join(key, k), join(at, k));
        match value {
            Value::Table(t) => walk(&key, &at, t, each),
            Value::Array(entries) if entries.iter().all(Value::is_table) => {
                for (i, t) in entries.iter().filter_map(Value::as_table).enumerate() {
                    walk(&key, &format!("{at}.{i}"), t, each);
                }
            }
            _ => each(&key, &at, value),
        }
    }
}

fn join(at: &str, key: &str) -> String {
    if at.is_empty() {
        key.to_string()
    } else {
        format!("{at}.{key}")
    }
}

fn without_indices(at: &str) -> String {
    at.split('.')
        .filter(|part| part.parse::<usize>().is_err())
        .collect::<Vec<_>>()
        .join(".")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vmlib::schema::*;

    /// Every field written out, so that one added to the schema does not compile here until it is
    /// filled in, and then has no rule.
    fn full() -> VmConfig {
        let nic = |port| NetworkEntry {
            mode: NetMode::Bridged,
            mac: "02:00:00:00:00:01".into(),
            ssh_port: port,
            uplink: Some("en0".into()),
        };
        VmConfig {
            config_version: CONFIG_VERSION,
            identity: Identity {
                name: Some("Full".into()),
                uuid: "u".into(),
                created: "t".into(),
                colour: Some("blue".into()),
            },
            hardware: Hardware::default(),
            disks: vec![DiskEntry {
                path: "disks/a.raw".into(),
                ro: false,
                format: Some(DiskFormat::Qcow2),
            }],
            cdroms: vec![CdromEntry {
                path: "/a.iso".into(),
            }],
            networks: vec![nic(2222)],
            network_off: Some(nic(0)),
            shares: vec![ShareEntry {
                name: Some("home".into()),
                path: "/a".into(),
                ro: false,
            }],
            boot: BootCfg {
                firmware: Some("/efi.fd".into()),
                logo: Some("/logo.bmp".into()),
                order: vec!["/a".into()],
            },
            display: DisplayCfg::default(),
            input: InputCfg::default(),
            power: PowerCfg::default(),
        }
    }

    #[test]
    fn every_setting_has_a_rule_and_every_rule_a_setting() {
        let mut keys = std::collections::BTreeSet::new();
        walk(
            "",
            "",
            &Table::try_from(full()).unwrap(),
            &mut |key, _, _| {
                keys.insert(key.to_string());
            },
        );
        let missing: Vec<_> = keys.iter().filter(|k| rule(k).is_none()).collect();
        assert!(
            missing.is_empty(),
            "say in RULES what a suspended session holds of these: {missing:?}"
        );
        let gone: Vec<_> = RULES.iter().filter(|(k, _)| !keys.contains(*k)).collect();
        assert!(gone.is_empty(), "no such settings: {gone:?}");
    }

    #[test]
    fn a_suspended_machine_takes_only_what_the_guest_does_not_have() {
        let base = full();
        let mut new = base.clone();
        new.identity.name = None;
        new.identity.colour = Some("red".into());
        new.networks[0].ssh_port = 2300;
        new.hardware.tpm = !base.hardware.tpm;
        new.hardware.nested_virt = !base.hardware.nested_virt;
        new.networks[0].mode = NetMode::Nat;
        new.networks[0].uplink = None;
        new.shares.clear();
        let mut want = base.clone();
        want.identity.name = None;
        want.identity.colour = Some("red".into());
        want.networks[0].ssh_port = 2300;
        let text = |c: &VmConfig| toml::to_string(c).unwrap();
        assert_eq!(text(&keep(&base, &new).unwrap()), text(&want));
    }

    #[test]
    fn a_held_setting_that_changed_is_named_once_and_in_words() {
        let cfg = full();
        let was = held(&cfg);
        assert_eq!(changed(&was, &cfg), Vec::<String>::new());

        let mut free = cfg.clone();
        free.identity.name = Some("Other".into());
        free.networks[0].ssh_port = 2300;
        free.display.metal_transport = !cfg.display.metal_transport;
        assert_eq!(
            changed(&was, &free),
            Vec::<String>::new(),
            "none of these stop a resume"
        );

        let mut now = cfg.clone();
        now.hardware.cpus = cfg.hardware.cpus + 1;
        now.shares[0].path = "/b".into();
        now.shares[0].ro = true;
        let how = changed(&was, &now);
        assert_eq!(how.len(), 2, "{how:?}");
        assert!(how[0].starts_with("the number of virtual CPUs (was "));
        assert!(how[1].starts_with("the shared folders "));
    }

    /// The order is held as what it comes to, not as the list that says it: a machine suspended
    /// in the usual order has no list, and one written under it would swap the drives.
    #[test]
    fn an_order_written_under_a_suspended_session_is_a_change() {
        let mut cfg = full();
        cfg.boot.order.clear();
        let was = held(&cfg);
        assert_eq!(was["boot.order"], "the usual one");

        let mut now = cfg.clone();
        now.boot.order = vec![cfg.cdroms[0].path.clone()];
        let how = changed(&was, &now);
        assert_eq!(
            how,
            ["the order the drives start in (was the usual one, now CD 1, disk 1)"]
        );
        // The same from a record written before there was an order to hold: it was the usual.
        let mut older = was.clone();
        older.remove("boot.order");
        assert_eq!(changed(&older, &now), how);
        assert_eq!(changed(&older, &cfg), Vec::<String>::new());

        // A list that spells the usual order out changes nothing.
        now.boot.order = vec![cfg.disks[0].path.clone(), cfg.cdroms[0].path.clone()];
        assert_eq!(changed(&was, &now), Vec::<String>::new());
    }

    /// A later limina holds more settings than the one that suspended the machine did.
    #[test]
    fn a_setting_the_record_does_not_know_stops_nothing() {
        let mut cfg = full();
        let mut was = held(&cfg);
        assert_eq!(
            was["display.gpu"], "auto",
            "in the record as in the message"
        );
        was.remove("hardware.battery");
        assert_eq!(changed(&was, &cfg), Vec::<String>::new());
        cfg.cdroms.push(cfg.cdroms[0].clone());
        assert_eq!(changed(&was, &cfg).len(), 1, "one more CD-ROM is a device");
    }

    /// The same machine, said otherwise.
    #[test]
    fn what_the_guest_gets_is_compared_and_not_the_spelling() {
        let mut cfg = full();
        cfg.hardware.memory = Memory("4G".into());
        cfg.display.window = true;
        cfg.hardware.snd = false;
        let was = held(&cfg);
        cfg.hardware.memory = Memory("4096".into());
        cfg.hardware.input = true;
        cfg.hardware.mic = true;
        assert_eq!(changed(&was, &cfg), Vec::<String>::new());
        cfg.display.window = false;
        cfg.hardware.input = false;
        assert_eq!(changed(&was, &cfg).len(), 2);
    }
}
