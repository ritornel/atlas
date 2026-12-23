//! HUB-SPEC.md §13.3 / §13.6–13.8 and §15.1 / §15.3 Discogs part builder.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::normalise::{clean_discogs_spelling, is_py_isdigit, normalise_title, plain};
use crate::positions::resolve_track_pos_precomputed;
use crate::roles::{classify_discogs_role, split_discogs_role_text};
use crate::{
    BuildError, BuildOptions, DiscogsEntry, DiscogsPart, DiscogsSelector, DiscogsSheet,
    DiscogsSheetRoles, FORMAT_VERSION, IndexedSource, NORM_VERSION, cmp_canonical_decimal,
    finalize_people_table, validate_edition_counts,
};

type CombinedCreditKey = (&'static str, String, Option<String>);
type CombinedCredits = BTreeMap<CombinedCreditKey, Option<BTreeSet<i64>>>;
type ScopesToRoles = BTreeMap<Option<Vec<i64>>, BTreeSet<usize>>;
type GroupedDiscogsClass = BTreeMap<usize, ScopesToRoles>;
type DiscogsEntryWithRoles = (DiscogsEntry, Vec<usize>);

#[derive(Debug)]
struct CollectedEdition<'a> {
    release_id: &'a str,
    track_list: Vec<String>,
    /// Key: `(class_code, final_person_key, role_opt)` -> `None` (album-wide)
    /// or `Some(sorted distinct places, possibly including -1)`.
    combined: CombinedCredits,
}

#[derive(Debug, PartialEq, Eq, Hash)]
enum SheetDedupKey {
    Base(DiscogsSheet),
    WithDetail(DiscogsSheet, DiscogsSheetRoles),
}

pub(crate) fn build_discogs_part_indexed(
    source: &IndexedSource,
    selector: &DiscogsSelector,
    options: &BuildOptions,
) -> Result<Option<DiscogsPart>, BuildError> {
    let selected_ids: Vec<&str> = match selector {
        DiscogsSelector::Master(master_id) => source
            .discogs_by_master
            .get(master_id.as_str())
            .map(|ids| ids.iter().map(String::as_str).collect())
            .unwrap_or_default(),
        DiscogsSelector::Releases(ids) => {
            let mut present: Vec<&str> = ids
                .iter()
                .map(String::as_str)
                .filter(|id| source.discogs_releases.contains_key(*id))
                .collect();
            present.sort_unstable_by(|a, b| cmp_canonical_decimal(a, b));
            present.dedup();
            present
        }
    };

    if selected_ids.is_empty() {
        return Ok(None);
    }

    // §13.3 Linked names over every credit row of the part's selected releases
    // (any role, classed or not).
    let remap = compute_linked_names(source, &selected_ids);

    // §13.7 Spellings population: count every source credit row once (including
    // left-out editions), after linked-name replacement and ID links, with
    // Discogs's trailing ` (<ASCII digits>)` suffix stripped.
    let mut spellings: HashMap<String, HashMap<String, u64>> = HashMap::new();
    for &rid in &selected_ids {
        if let Some(credits) = source.discogs_credits.get(rid) {
            for credit in credits {
                let raw_key = raw_credit_key(&credit.artist_id, &credit.artist_name);
                let remapped = remap
                    .get(raw_key.as_str())
                    .map(String::as_str)
                    .unwrap_or(raw_key.as_str());
                let final_key = source.id_join(remapped);
                if !final_key.is_empty() {
                    let chosen = if !credit.credited_as.is_empty() {
                        credit.credited_as.as_str()
                    } else {
                        credit.artist_name.as_str()
                    };
                    let cleaned = clean_discogs_spelling(chosen);
                    *spellings
                        .entry(final_key.to_owned())
                        .or_default()
                        .entry(cleaned.to_owned())
                        .or_insert(0) += 1;
                }
            }
        }
    }

    // §13.3 / §13.8 Build each edition's track list and classed sheet in
    // ascending numeric release_id order, keeping release_id reachable.
    let mut collected: Vec<CollectedEdition<'_>> = Vec::new();
    let mut left_out: Vec<&str> = Vec::new();

    for &rid in &selected_ids {
        let lines = source
            .discogs_tracks
            .get(rid)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let norm_line_titles: Vec<String> = lines
            .iter()
            .map(|l| normalise_title(Some(&l.title)))
            .collect();
        let norm_positions: Vec<String> = lines.iter().map(|l| l.norm_position.clone()).collect();

        let has_any_pos = lines.iter().any(|l| !l.position.is_empty());
        let mut track_list: Vec<String> = Vec::new();
        let mut title_to_place: HashMap<String, i64> = HashMap::new();
        for (idx, line) in lines.iter().enumerate() {
            if has_any_pos && line.position.is_empty() {
                continue;
            }
            let nt = &norm_line_titles[idx];
            if !title_to_place.contains_key(nt) {
                let place = track_list.len() as i64;
                title_to_place.insert(nt.clone(), place);
                track_list.push(nt.clone());
            }
        }

        let mut combined: CombinedCredits = BTreeMap::new();

        if let Some(credits) = source.discogs_credits.get(rid) {
            for credit in credits {
                let raw_key = raw_credit_key(&credit.artist_id, &credit.artist_name);
                if raw_key.is_empty() {
                    continue;
                }
                let remapped = remap
                    .get(raw_key.as_str())
                    .map(String::as_str)
                    .unwrap_or(raw_key.as_str());
                let final_key = source.id_join(remapped);
                if final_key.is_empty() {
                    continue;
                }

                let parsed_roles = split_discogs_role_text(&credit.role);
                if parsed_roles.is_empty() {
                    continue;
                }

                // Resolve track placement only when at least one role piece has a class.
                let mut classed: Vec<(&'static str, &str)> = Vec::new();
                for (role, detail) in parsed_roles {
                    if let Some(class) = classify_discogs_role(role, detail) {
                        classed.push((class.code(), role));
                    }
                }
                if classed.is_empty() {
                    continue;
                }

                let line_indices = if credit.track_pos.is_empty() {
                    None
                } else {
                    resolve_track_pos_precomputed(&credit.track_pos, &norm_positions)
                };

                for (code, role) in classed {
                    let role_opt = options.emit_detail.then(|| role.to_owned());
                    let entry_key = (code, final_key.to_owned(), role_opt);
                    match &line_indices {
                        None => {
                            combined.insert(entry_key, None);
                        }
                        Some(indices) => {
                            let scope = combined
                                .entry(entry_key)
                                .or_insert_with(|| Some(BTreeSet::new()));
                            if let Some(places) = scope {
                                for &line_idx in indices {
                                    let nt = &norm_line_titles[line_idx];
                                    let place = title_to_place.get(nt).copied().unwrap_or(-1);
                                    places.insert(place);
                                }
                            }
                        }
                    }
                }
            }
        }

        if combined.is_empty() {
            left_out.push(rid);
            continue;
        }
        collected.push(CollectedEdition {
            release_id: rid,
            track_list,
            combined,
        });
    }

    if collected.is_empty() {
        return Ok(None);
    }

    // §15.3 When edition identity is enabled, every selected release ID (both
    // kept and left-out) must fit in `1..=2^63-1`.
    if options.emit_identity {
        for &rid in &selected_ids {
            parse_positive_i64(rid)?;
        }
    }

    // §13.8.7 `p`: exactly the keys used in kept editions, in scalar order.
    let mut used_keys: BTreeSet<String> = BTreeSet::new();
    let mut used_roles: BTreeSet<String> = BTreeSet::new();
    for ed in &collected {
        for (_, who, role_opt) in ed.combined.keys() {
            used_keys.insert(who.clone());
            if let Some(role) = role_opt {
                used_roles.insert(role.clone());
            }
        }
    }
    let (people_table, person_index) = finalize_people_table(&used_keys, &spellings);
    let roles_vec: Vec<String> = used_roles.into_iter().collect();
    let role_index: HashMap<&str, usize> = roles_vec
        .iter()
        .enumerate()
        .map(|(i, r)| (r.as_str(), i))
        .collect();

    // §13.8.3–5 / §15.1 Deduplicate track lists `t` and sheets `s` (with `sr`
    // when `emit_detail` is on) in order of first kept edition.
    let mut t_index: HashMap<Vec<String>, usize> = HashMap::new();
    let mut t_lists: Vec<Vec<String>> = Vec::new();
    let mut s_index: HashMap<SheetDedupKey, usize> = HashMap::new();
    let mut s_sheets: Vec<DiscogsSheet> = Vec::new();
    let mut sr_sheets: Vec<DiscogsSheetRoles> = Vec::new();
    let mut edition_rows: BTreeMap<(usize, usize), (u64, Vec<&str>)> = BTreeMap::new();

    for ed in &collected {
        // Group `(code, who, role_opt) -> scope` into `code -> person_idx -> scope -> {role_idx}`.
        let mut grouped: BTreeMap<&'static str, GroupedDiscogsClass> = BTreeMap::new();
        for ((code, who, role_opt), places_opt) in &ed.combined {
            let Some(&p_idx) = person_index.get(who.as_str()) else {
                continue;
            };
            let scope = places_opt
                .as_ref()
                .map(|set| set.iter().copied().collect::<Vec<i64>>());
            let role_set = grouped
                .entry(*code)
                .or_default()
                .entry(p_idx)
                .or_default()
                .entry(scope)
                .or_default();
            if let Some(role) = role_opt
                && let Some(&r_idx) = role_index.get(role.as_str())
            {
                role_set.insert(r_idx);
            }
        }

        let mut doc_sheet: DiscogsSheet = BTreeMap::new();
        let mut role_sheet: DiscogsSheetRoles = BTreeMap::new();
        for (code, by_person) in grouped {
            let mut entries_with_roles: Vec<DiscogsEntryWithRoles> = Vec::new();
            for (p_idx, by_scope) in by_person {
                for (scope, role_set) in by_scope {
                    let r_vec: Vec<usize> = role_set.into_iter().collect();
                    entries_with_roles.push(((p_idx, scope), r_vec));
                }
            }
            // §15.1 sort: person_idx, album-wide (`None`) before track places
            // (`Some`), places lexicographically, then role indexes.
            entries_with_roles.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let mut class_entries = Vec::with_capacity(entries_with_roles.len());
            let mut class_roles = Vec::with_capacity(entries_with_roles.len());
            for (entry, r_vec) in entries_with_roles {
                class_entries.push(entry);
                class_roles.push(r_vec);
            }
            doc_sheet.insert(code.to_owned(), class_entries);
            if options.emit_detail {
                role_sheet.insert(code.to_owned(), class_roles);
            }
        }

        let t_id = if let Some(&existing) = t_index.get(&ed.track_list) {
            existing
        } else {
            let id = t_lists.len();
            t_index.insert(ed.track_list.clone(), id);
            t_lists.push(ed.track_list.clone());
            id
        };

        let dedup_key = if options.emit_detail {
            SheetDedupKey::WithDetail(doc_sheet.clone(), role_sheet.clone())
        } else {
            SheetDedupKey::Base(doc_sheet.clone())
        };
        let s_id = if let Some(&existing) = s_index.get(&dedup_key) {
            existing
        } else {
            let id = s_sheets.len();
            s_index.insert(dedup_key, id);
            s_sheets.push(doc_sheet);
            if options.emit_detail {
                sr_sheets.push(role_sheet);
            }
            id
        };

        let row = edition_rows
            .entry((t_id, s_id))
            .or_insert_with(|| (0, Vec::new()));
        row.0 = row.0.checked_add(1).ok_or(BuildError::CountOverflow)?;
        row.1.push(ed.release_id);
    }

    validate_edition_counts(edition_rows.values().map(|(n, _)| *n))?;

    let mut e_rows: Vec<(usize, usize, u64)> = Vec::with_capacity(edition_rows.len());
    let mut ei_rows: Vec<Vec<i64>> = Vec::new();
    for ((t_id, s_id), (count, rids)) in edition_rows {
        e_rows.push((t_id, s_id, count));
        if options.emit_identity {
            ei_rows.push(encode_release_deltas(&rids)?);
        }
    }

    // §13.8.8 `a`: distinct artist IDs across every selected release (including
    // left-out editions), dropping empty and `"0"`, each looked up once in ID links.
    let mut acts_set: BTreeSet<String> = BTreeSet::new();
    for &rid in &selected_ids {
        if let Some(release) = source.discogs_releases.get(rid) {
            for raw_aid in release.artist_ids.split('|') {
                if !raw_aid.is_empty() && raw_aid != "0" {
                    acts_set.insert(source.id_join(raw_aid).to_owned());
                }
            }
        }
    }
    let acts: Vec<String> = acts_set.into_iter().collect();

    let (r_roles, sr) = if options.emit_detail {
        (Some(roles_vec), Some(sr_sheets))
    } else {
        (None, None)
    };
    let (ei, en) = if options.emit_identity {
        (Some(ei_rows), Some(encode_release_deltas(&left_out)?))
    } else {
        (None, None)
    };

    Ok(Some(DiscogsPart {
        r_roles,
        a: acts,
        e: e_rows,
        ei,
        en,
        format_version: FORMAT_VERSION,
        norm_version: NORM_VERSION,
        p: people_table,
        s: s_sheets,
        sr,
        t: t_lists,
    }))
}

fn raw_credit_key(artist_id: &str, artist_name: &str) -> String {
    if !artist_id.is_empty() && artist_id != "0" {
        artist_id.to_owned()
    } else {
        plain(artist_name)
    }
}

fn compute_linked_names(source: &IndexedSource, selected_ids: &[&str]) -> HashMap<String, String> {
    let mut by_spelling: HashMap<String, HashSet<String>> = HashMap::new();
    for &rid in selected_ids {
        let Some(credits) = source.discogs_credits.get(rid) else {
            continue;
        };
        for credit in credits {
            let key = raw_credit_key(&credit.artist_id, &credit.artist_name);
            if key.is_empty() || !key.chars().all(is_py_isdigit) {
                continue;
            }
            let sp1 = plain(&credit.artist_name);
            if !sp1.is_empty() {
                by_spelling.entry(sp1).or_default().insert(key.clone());
            }
            if !credit.credited_as.is_empty() {
                let sp2 = plain(&credit.credited_as);
                if !sp2.is_empty() {
                    by_spelling.entry(sp2).or_default().insert(key.clone());
                }
            }
        }
    }
    let mut remap = HashMap::new();
    for (spelling, ids) in by_spelling {
        if ids.len() == 1
            && let Some(only) = ids.into_iter().next()
        {
            remap.insert(spelling, only);
        }
    }
    remap
}

fn parse_positive_i64(id: &str) -> Result<i64, BuildError> {
    match id.parse::<i64>() {
        Ok(val) if val >= 1 => Ok(val),
        _ => Err(BuildError::ReleaseIdOutOfRange(id.to_owned())),
    }
}

fn encode_release_deltas(ids: &[&str]) -> Result<Vec<i64>, BuildError> {
    let mut parsed: Vec<i64> = Vec::with_capacity(ids.len());
    for &id in ids {
        parsed.push(parse_positive_i64(id)?);
    }
    parsed.sort_unstable();
    let mut out = Vec::with_capacity(parsed.len());
    let mut prev = 0i64;
    for val in parsed {
        let delta = val
            .checked_sub(prev)
            .ok_or_else(|| BuildError::ReleaseIdOutOfRange(val.to_string()))?;
        out.push(delta);
        prev = val;
    }
    Ok(out)
}
