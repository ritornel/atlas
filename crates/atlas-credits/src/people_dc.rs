//! Which people have an album on their page because Discogs credits them (`people.dc`).

use std::collections::{BTreeMap, BTreeSet};

use crate::DiscogsPart;
use crate::roles::RoleClass;

/// The people whose page lists the album of `part`, each with the class they are credited in.
///
/// Someone is listed in a class if at least two editions credit them there, and at least
/// half of the editions that credit anyone in it. The vote knows no listener: it is taken
/// once, over all editions, when the atlas is compiled.
///
/// With `one_is_enough`, a part that holds a single edition needs one vote, since there is
/// no second to agree with it. A part has every edition that credits someone in any class,
/// also in one that is not on people's pages.
///
/// The five studio classes always count. `include_pressing_classes` adds mastering (`M`)
/// and artwork (`a`).
pub fn derive_people_dc(
    part: &DiscogsPart,
    include_pressing_classes: bool,
    one_is_enough: bool,
) -> Vec<(String, RoleClass)> {
    let single = matches!(part.e.as_slice(), [(_, _, 1)]);
    let least: u128 = if one_is_enough && single { 1 } else { 2 };
    let pressing: &[RoleClass] = if include_pressing_classes {
        &[RoleClass::Mastering, RoleClass::Artwork]
    } else {
        &[]
    };

    let mut out = BTreeSet::new();

    for &class in RoleClass::STUDIO.iter().chain(pressing) {
        let code = class.code();
        let mut denom: u128 = 0;
        let mut votes: BTreeMap<usize, u128> = BTreeMap::new();

        for &(_t_idx, s_idx, count) in &part.e {
            let Some(sheet) = part.s.get(s_idx) else {
                continue;
            };
            let Some(entries) = sheet.get(code) else {
                continue;
            };
            if entries.is_empty() {
                continue;
            }
            let c128 = u128::from(count);
            denom += c128;
            // Deduplicate person_idx within one sheet (needed when §15 splits
            // a person's entries by role).
            let mut seen = BTreeSet::new();
            for &(person_idx, _) in entries {
                if seen.insert(person_idx) {
                    *votes.entry(person_idx).or_insert(0) += c128;
                }
            }
        }

        for (person_idx, count) in votes {
            if count >= least
                && count.saturating_mul(2) >= denom
                && let Some((key, _, _)) = part.p.get(person_idx)
            {
                out.insert((key.clone(), class));
            }
        }
    }

    out.into_iter().collect()
}
