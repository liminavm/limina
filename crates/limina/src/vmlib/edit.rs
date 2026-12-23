// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Changing a `vm.toml` that a person also edits.
//!
//! The file is the user's: it can carry comments, an order of its own, keys a newer limina knows
//! and this one does not, and an edit made in a text editor while the Settings window was open. So
//! a save writes only what changed between the definition the window opened on and the one it wants,
//! into the file as it is now.

use anyhow::{Context, Result};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, TableLike};

use super::schema::VmConfig;

/// `text`, the `vm.toml` now on disk, with what differs between `from` and `to` changed in it.
pub fn apply(text: &str, from: &VmConfig, to: &VmConfig) -> Result<String> {
    let mut doc: DocumentMut = text.parse().context("vm.toml is not valid now")?;
    let (from, to) = (document(from)?, document(to)?);
    merge(doc.as_table_mut(), from.as_table(), to.as_table(), "")?;
    Ok(doc.to_string())
}

/// `cfg` as this limina writes it, with every key it knows.
fn document(cfg: &VmConfig) -> Result<DocumentMut> {
    toml::to_string_pretty(cfg)
        .context("serializing vm.toml")?
        .parse()
        .context("reading back a serialized vm.toml")
}

fn merge(now: &mut dyn TableLike, from: &Table, to: &Table, path: &str) -> Result<()> {
    for (key, _) in from {
        if !to.contains_key(key) {
            now.remove(key);
        }
    }
    for (key, want) in to {
        let was = from.get(key);
        if was.is_some_and(|was| was.to_string() == want.to_string()) {
            continue;
        }
        let path = format!("{path}{key}");
        // A section left out takes only what changed in it: the rest keeps following the defaults.
        if !now.contains_key(key) && matches!((was, want), (Some(Item::Table(_)), Item::Table(_))) {
            now.insert(key, Item::Table(Table::new()));
        }
        match (now.get_mut(key), was, want) {
            (Some(Item::ArrayOfTables(now)), Some(Item::ArrayOfTables(was)), want)
                if want.is_array_of_tables() =>
            {
                merge_entries(now, was, want.as_array_of_tables().expect("checked"), &path)?;
            }
            (Some(now), Some(Item::Table(was)), Item::Table(want)) if now.is_table_like() => {
                let now = now.as_table_like_mut().expect("checked");
                merge(now, was, want, &format!("{path}."))?;
            }
            // A value: the comment after it on its line stays.
            (Some(Item::Value(now)), _, Item::Value(want)) => {
                let decor = now.decor().clone();
                *now = want.clone();
                *now.decor_mut() = decor;
            }
            _ => {
                let mut want = want.clone();
                place_last(&mut want);
                now.insert(key, want);
            }
        }
    }
    Ok(())
}

/// The entries of a `[[key]]` list, matched by their place in it.
fn merge_entries(
    now: &mut ArrayOfTables,
    from: &ArrayOfTables,
    to: &ArrayOfTables,
    path: &str,
) -> Result<()> {
    anyhow::ensure!(
        now.len() == from.len(),
        "vm.toml was changed by something else: it has {} [[{path}]] where there were {}",
        now.len(),
        from.len()
    );
    // What was taken out of the middle must not leave its neighbours' comments on the wrong entry.
    let mut kept: Vec<&Table> = from.iter().collect();
    while kept.len() > to.len() {
        let gone = (0..to.len())
            .find(|&i| kept[i].to_string() != to.get(i).map(Table::to_string).unwrap_or_default())
            .unwrap_or(to.len());
        kept.remove(gone);
        now.remove(gone);
    }
    for (i, want) in to.iter().enumerate() {
        match (now.get_mut(i), kept.get(i)) {
            (Some(now), Some(was)) => merge(now, was, want, &format!("{path}[{i}]."))?,
            _ => {
                let mut want = Item::Table(want.clone());
                place_last(&mut want);
                now.push(want.into_table().expect("a table"));
            }
        }
    }
    Ok(())
}

/// Forget where in its own document a table stood, so that it goes where it is put.
fn place_last(item: &mut Item) {
    match item {
        Item::Table(t) => {
            t.set_position(None);
            for (_, item) in t.iter_mut() {
                place_last(item);
            }
        }
        Item::ArrayOfTables(a) => {
            for t in a.iter_mut() {
                t.set_position(None);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vmlib::bundle::tests::{basic_opts, scratch_library};
    use crate::vmlib::import::create;

    fn definition() -> VmConfig {
        let lib = scratch_library("edit");
        let cfg = create(&basic_opts("Edited"), &lib).unwrap().load().unwrap();
        std::fs::remove_dir_all(&lib).ok();
        cfg
    }

    fn read(text: &str) -> VmConfig {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn a_change_leaves_everything_else_as_written() {
        let from = definition();
        let text = toml::to_string_pretty(&from).unwrap();
        let text = text
            .replacen(
                "[hardware]\n",
                "# The big one.\n[hardware]\nwarp_drive = 9 # not yet\n",
                1,
            )
            .replacen(
                &format!("cpus = {}", from.hardware.cpus),
                &format!("cpus = {}   # was slow with 2", from.hardware.cpus),
                1,
            );
        assert!(
            text.contains("warp_drive") && text.contains("was slow"),
            "{text}"
        );
        let mut to = from.clone();
        to.hardware.cpus = 7;
        let out = apply(&text, &from, &to).unwrap();
        let expected = text.replacen(&format!("cpus = {} ", from.hardware.cpus), "cpus = 7 ", 1);
        assert_eq!(out, expected);
        assert_eq!(apply(&text, &from, &from).unwrap(), text);
    }

    #[test]
    fn a_key_left_out_stays_out_until_it_is_changed() {
        let from = definition();
        let text = format!(
            "config_version = 1\n\n[identity]\nname = \"Edited\"\nuuid = {:?}\ncreated = {:?}\n",
            from.identity.uuid, from.identity.created
        );
        let from = read(&text);
        let mut to = from.clone();
        to.hardware.cpus = 7;
        let out = apply(&text, &from, &to).unwrap();
        assert_eq!(out, format!("{text}\n[hardware]\ncpus = 7\n"));
    }

    #[test]
    fn an_edit_made_meanwhile_survives_unless_it_is_the_same_setting() {
        let from = definition();
        let mut meanwhile = from.clone();
        meanwhile.hardware.memory = crate::vmlib::schema::Memory("3G".into());
        meanwhile.hardware.cpus = 3;
        let mut to = from.clone();
        to.hardware.cpus = 7;
        let text = toml::to_string_pretty(&meanwhile).unwrap();
        let out = read(&apply(&text, &from, &to).unwrap());
        assert_eq!(out.hardware.memory.0, "3G");
        assert_eq!(out.hardware.cpus, 7);
    }

    #[test]
    fn lists_change_entry_by_entry() {
        let mut from = definition();
        let nic = from.networks[0].clone();
        from.networks.push(nic.clone());
        from.networks[1].ssh_port = 2300;
        let text = toml::to_string_pretty(&from).unwrap();
        let second = text.rfind("[[network]]").unwrap();
        let text = format!("{}# spare\n{}", &text[..second], &text[second..]);
        // The first one is turned off, as Settings does it.
        let mut to = from.clone();
        to.network_off = Some(to.networks.remove(0));
        let out = apply(&text, &from, &to).unwrap();
        assert!(out.contains("# spare\n[[network]]"), "{out}");
        let back = read(&out);
        assert_eq!(back.networks.len(), 1);
        assert_eq!(back.networks[0].ssh_port, 2300);
        assert_eq!(back.network_off.unwrap().ssh_port, nic.ssh_port);
        // And on again.
        let off = read(&out);
        let mut on = off.clone();
        on.networks.insert(0, on.network_off.take().unwrap());
        let back = read(&apply(&out, &off, &on).unwrap());
        assert_eq!(
            toml::to_string(&back).unwrap(),
            toml::to_string(&from).unwrap()
        );
        // Another entry since: which one was meant is a guess.
        let err = apply(&out, &from, &from.clone()).map(|_| ());
        assert!(err.is_ok(), "nothing to change, nothing to refuse");
        let mut other = from.clone();
        other.networks[0].ssh_port = 2301;
        assert!(apply(&out, &from, &other).is_err());
    }
}
