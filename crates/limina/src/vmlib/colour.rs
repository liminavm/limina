// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! A machine's colour: its swatch, its tile and its share of the Mac memory bar in the control
//! center. A machine is given one no other machine in its library has, and keeps it: it is
//! written into its definition when it is made. One whose definition has none (made before
//! colours were kept) is given one as the library is read, the oldest first. Someone may still
//! set two machines to the same colour in Settings; nothing else ever does.

use std::path::Path;

/// The colours, by the names `vm.toml` keeps them under. Red is left out: it says "something is
/// wrong" in the same window, and grey is the memory bar's macOS and apps.
pub const PALETTE: [&str; 11] = [
    "blue", "orange", "green", "purple", "pink", "teal", "indigo", "yellow", "brown", "mint",
    "cyan",
];

/// The palette index of a colour's name, if it is one.
pub fn index_of(name: &str) -> Option<usize> {
    PALETTE
        .iter()
        .position(|c| c.eq_ignore_ascii_case(name.trim()))
}

/// The colour a machine leans to, from its bundle folder's name (which a rename leaves alone).
/// Over the first eight colours only: the palette these were before colours were kept, so a
/// machine from then keeps the colour it had unless an older one has it.
fn preferred(key: &str) -> usize {
    const BEFORE: usize = 8;
    let h = key
        .bytes()
        .fold(0usize, |h, b| h.wrapping_mul(31).wrapping_add(b as usize));
    h % BEFORE
}

/// A colour for a machine keyed `key` that none of `taken` is: the one it leans to if free, else
/// the next free one round the palette. With every colour taken, the one it leans to.
pub fn pick(key: &str, taken: &[usize]) -> usize {
    let first = preferred(key);
    (0..PALETTE.len())
        .map(|k| (first + k) % PALETTE.len())
        .find(|c| !taken.contains(c))
        .unwrap_or(first)
}

/// One machine of a library, as [`assign`] needs it.
pub struct Machine<'a> {
    /// Its bundle folder's name.
    pub key: &'a str,
    /// When it was made (RFC 3339, which sorts as time does); empty when it cannot be read.
    pub created: &'a str,
    /// The colour its definition names, if any.
    pub kept: Option<usize>,
}

/// Every machine's colour, in `machines`' order: its own if its definition names one; otherwise
/// one no other machine has, given out oldest first, so a machine made later never takes an
/// older one's colour.
pub fn assign(machines: &[Machine<'_>]) -> Vec<usize> {
    let mut colours: Vec<Option<usize>> = machines.iter().map(|m| m.kept).collect();
    let mut taken: Vec<usize> = colours.iter().flatten().copied().collect();
    let mut order: Vec<usize> = (0..machines.len())
        .filter(|&i| machines[i].kept.is_none())
        .collect();
    // Unreadable ones (no creation time) last, then by age, then by folder for a stable order.
    order.sort_by_key(|&i| {
        let m = &machines[i];
        (m.created.is_empty(), m.created, m.key)
    });
    for i in order {
        let c = pick(machines[i].key, &taken);
        taken.push(c);
        colours[i] = Some(c);
    }
    colours.into_iter().map(|c| c.unwrap_or(0)).collect()
}

/// The colours the machines in `dir` have now, for a new machine to avoid.
pub fn taken_in(dir: &Path) -> Vec<usize> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let bundles: Vec<super::bundle::VmBundle> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir() && p.extension().and_then(|e| e.to_str()) == Some(super::bundle::BUNDLE_EXT)
        })
        .map(super::bundle::VmBundle::new)
        .collect();
    let keys: Vec<String> = bundles.iter().map(|b| b.dir_name()).collect();
    let cfgs: Vec<Option<super::schema::VmConfig>> =
        bundles.iter().map(|b| b.load().ok()).collect();
    let machines: Vec<Machine<'_>> = keys
        .iter()
        .zip(&cfgs)
        .map(|(key, cfg)| Machine {
            key,
            created: cfg.as_ref().map_or("", |c| c.identity.created.as_str()),
            kept: cfg
                .as_ref()
                .and_then(|c| c.identity.colour.as_deref())
                .and_then(index_of),
        })
        .collect();
    assign(&machines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m<'a>(key: &'a str, created: &'a str, kept: Option<usize>) -> Machine<'a> {
        Machine { key, created, kept }
    }

    #[test]
    fn names_round_trip() {
        for (i, name) in PALETTE.iter().enumerate() {
            assert_eq!(index_of(name), Some(i));
        }
        assert_eq!(index_of(" Orange "), Some(1));
        assert_eq!(index_of("red"), None);
    }

    #[test]
    fn no_two_machines_share_a_colour_unless_kept() {
        // Many machines leaning to the same colour still get different ones.
        let keys: Vec<String> = (0..PALETTE.len()).map(|i| format!("vm{i}")).collect();
        let machines: Vec<Machine<'_>> = keys
            .iter()
            .map(|k| m(k, "2026-01-01T00:00:00Z", None))
            .collect();
        let mut got = assign(&machines);
        got.sort_unstable();
        got.dedup();
        assert_eq!(got.len(), PALETTE.len(), "{got:?}");

        // A colour someone set is theirs, even when it is another machine's too.
        let both = assign(&[m("a", "1", Some(3)), m("b", "2", Some(3))]);
        assert_eq!(both, [3, 3]);
        // And no machine left to the palette takes it.
        let c = assign(&[m("a", "1", Some(preferred("c"))), m("c", "2", None)]);
        assert_ne!(c[1], c[0]);
    }

    #[test]
    fn a_newer_machine_never_moves_an_older_ones_colour() {
        let old = assign(&[m("Alpha", "2026-01-01", None)]);
        let with_new = assign(&[
            m("Alpha", "2026-01-01", None),
            m("Beta", "2026-06-01", None),
        ]);
        assert_eq!(with_new[0], old[0]);
        // The newer one, listed first, still gives way to the older.
        let reordered = assign(&[
            m("Beta", "2026-06-01", None),
            m("Alpha", "2026-01-01", None),
        ]);
        assert_eq!(reordered[1], old[0]);
        assert_ne!(reordered[0], reordered[1]);
        // A newer machine leaning to the older one's colour gets the next one.
        let clash = (0..)
            .map(|i| format!("k{i}"))
            .find(|k| preferred(k) == preferred("Alpha"))
            .unwrap();
        let got = assign(&[
            m(&clash, "2026-06-01", None),
            m("Alpha", "2026-01-01", None),
        ]);
        assert_eq!(got[1], preferred("Alpha"));
        assert_ne!(got[0], got[1]);
    }

    #[test]
    fn machines_made_in_one_library_get_different_colours() {
        use crate::vmlib::bundle::tests::{basic_opts, scratch_library};
        let lib = scratch_library("colours");
        let mut kept = Vec::new();
        for name in [
            "Alpha Box",
            "Build Box",
            "Headless Box",
            "Zeta",
            "Fedora Test",
        ] {
            let bundle = crate::vmlib::import::create(&basic_opts(name), &lib).unwrap();
            let cfg = bundle.load().unwrap();
            kept.push(index_of(cfg.identity.colour.as_deref().unwrap()).unwrap());
        }
        let mut distinct = kept.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), kept.len(), "{kept:?}");
        assert_eq!(taken_in(&lib).len(), kept.len());
        let _ = std::fs::remove_dir_all(&lib);
    }

    #[test]
    fn pick_avoids_what_is_taken() {
        let first = preferred("x");
        assert_eq!(pick("x", &[]), first);
        assert_eq!(pick("x", &[first]), (first + 1) % PALETTE.len());
        let all: Vec<usize> = (0..PALETTE.len()).collect();
        assert_eq!(pick("x", &all), first);
    }
}
