//! HUB-SPEC.md §13.9 and §15.2 MusicBrainz part builder.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::roles::{classify_mb_relation, format_mb_role_string, split_mb_attributes};
use crate::{
    BuildError, BuildOptions, FORMAT_VERSION, IndexedSource, MbPart, MbRecordingEntry,
    MbReleaseCredits, MbReleaseRowEntry, MbRoleMap, NORM_VERSION, cmp_canonical_decimal,
    finalize_people_table,
};

type UnitsToRoles = BTreeMap<Vec<i64>, BTreeSet<usize>>;
type GroupedMbClass = BTreeMap<usize, UnitsToRoles>;
type MbEntryWithRoles = (MbRecordingEntry, Vec<usize>);

#[derive(Debug)]
struct ListAccumulator<'a> {
    count: u64,
    first_release_id: &'a str,
    release_credits: BTreeSet<(&'static str, String, Option<String>)>,
}

pub(crate) fn build_mb_part_indexed(
    source: &IndexedSource,
    group_gid: &str,
    options: &BuildOptions,
) -> Result<Option<MbPart>, BuildError> {
    let Some(group) = source.mb_groups_by_gid.get(group_gid) else {
        return Ok(None);
    };

    let releases = source
        .mb_releases_by_group
        .get(group.id.as_str())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    // §13.9.1–2 Group releases with identical `(norm_title, recording)` track
    // sequences, keeping repeats, and collect studio release relationships.
    let mut lists: HashMap<Vec<(String, String)>, ListAccumulator<'_>> = HashMap::new();
    let mut distinct_recordings: BTreeSet<&str> = BTreeSet::new();

    for release in releases {
        let tracks = source
            .mb_tracks_by_release
            .get(release.id.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut seq: Vec<(String, String)> = Vec::with_capacity(tracks.len());
        for tr in tracks {
            seq.push((tr.norm_name.clone(), tr.recording.clone()));
            distinct_recordings.insert(tr.recording.as_str());
        }

        let acc = lists.entry(seq).or_insert_with(|| ListAccumulator {
            count: 0,
            first_release_id: release.id.as_str(),
            release_credits: BTreeSet::new(),
        });
        acc.count = acc.count.checked_add(1).ok_or(BuildError::CountOverflow)?;

        if let Some(rels) = source.mb_release_rels.get(release.id.as_str()) {
            for rel in rels {
                let attrs = split_mb_attributes(&rel.attributes);
                if let Some(class) = classify_mb_relation(&rel.rel_type, &attrs)
                    && class.is_studio()
                {
                    let role_opt = options
                        .emit_detail
                        .then(|| format_mb_role_string(&rel.rel_type, &attrs));
                    acc.release_credits
                        .insert((class.code(), rel.artist.clone(), role_opt));
                }
            }
        }
    }

    // §13.9.4 Recording & performed-work studio credits.
    let mut distinct_works: BTreeSet<&str> = BTreeSet::new();
    let mut rec_credits: BTreeMap<(&'static str, String, Option<String>), BTreeSet<&str>> =
        BTreeMap::new();

    for &rec in &distinct_recordings {
        if let Some(rels) = source.mb_recording_rels.get(rec) {
            for rel in rels {
                let attrs = split_mb_attributes(&rel.attributes);
                if let Some(class) = classify_mb_relation(&rel.rel_type, &attrs)
                    && class.is_studio()
                {
                    let role_opt = options
                        .emit_detail
                        .then(|| format_mb_role_string(&rel.rel_type, &attrs));
                    rec_credits
                        .entry((class.code(), rel.artist.clone(), role_opt))
                        .or_default()
                        .insert(rec);
                }
            }
        }
        if let Some(works) = source.mb_performances.get(rec) {
            for work in works {
                distinct_works.insert(work.as_str());
                if let Some(w_rels) = source.mb_work_rels.get(work.as_str()) {
                    for rel in w_rels {
                        let attrs = split_mb_attributes(&rel.attributes);
                        if let Some(class) = classify_mb_relation(&rel.rel_type, &attrs)
                            && class.is_studio()
                        {
                            let role_opt = options
                                .emit_detail
                                .then(|| format_mb_role_string(&rel.rel_type, &attrs));
                            rec_credits
                                .entry((class.code(), rel.artist.clone(), role_opt))
                                .or_default()
                                .insert(rec);
                        }
                    }
                }
            }
        }
    }

    // §13.9.8 No part when `c` and `r` would both be empty.
    if rec_credits.is_empty() && lists.values().all(|e| e.release_credits.is_empty()) {
        return Ok(None);
    }

    // §13.7 Spellings population: every relationship row of the part's releases,
    // each distinct recording on their tracks, and each distinct work those
    // recordings perform (all types, studio or not).
    let mut spellings: HashMap<String, HashMap<String, u64>> = HashMap::new();
    let mut count_rel = |artist: &str, name: &str, credit: &str| {
        if !artist.is_empty() {
            let chosen = if !credit.is_empty() { credit } else { name };
            *spellings
                .entry(artist.to_owned())
                .or_default()
                .entry(chosen.to_owned())
                .or_insert(0) += 1;
        }
    };
    for release in releases {
        if let Some(rels) = source.mb_release_rels.get(release.id.as_str()) {
            for rel in rels {
                count_rel(&rel.artist, &rel.name, &rel.credit);
            }
        }
    }
    for &rec in &distinct_recordings {
        if let Some(rels) = source.mb_recording_rels.get(rec) {
            for rel in rels {
                count_rel(&rel.artist, &rel.name, &rel.credit);
            }
        }
    }
    for &work in &distinct_works {
        if let Some(rels) = source.mb_work_rels.get(work) {
            for rel in rels {
                count_rel(&rel.artist, &rel.name, &rel.credit);
            }
        }
    }

    // §13.9.2 Order track lists by release count descending, then lowest release ID.
    let mut ordered_lists: Vec<(Vec<(String, String)>, ListAccumulator<'_>)> =
        lists.into_iter().collect();
    ordered_lists.sort_by(|a, b| {
        Reverse(a.1.count)
            .cmp(&Reverse(b.1.count))
            .then_with(|| cmp_canonical_decimal(a.1.first_release_id, b.1.first_release_id))
    });

    // §13.9.3 Number distinct recordings in scalar order of recording MBID.
    let mut all_units: BTreeSet<&str> = BTreeSet::new();
    for (seq, _) in &ordered_lists {
        for (_, rec) in seq {
            all_units.insert(rec.as_str());
        }
    }
    for recs in rec_credits.values() {
        for &rec in recs {
            all_units.insert(rec);
        }
    }
    let unit_index: HashMap<&str, i64> = all_units
        .iter()
        .enumerate()
        .map(|(i, &rec)| (rec, i as i64))
        .collect();

    // §13.9.6 `p` and §15.2 `R`.
    let mut used_people: BTreeSet<String> = BTreeSet::new();
    let mut used_roles: BTreeSet<String> = BTreeSet::new();
    for (_, who, role_opt) in rec_credits.keys() {
        used_people.insert(who.clone());
        if let Some(role) = role_opt {
            used_roles.insert(role.clone());
        }
    }
    for (_, acc) in &ordered_lists {
        for (_, who, role_opt) in &acc.release_credits {
            used_people.insert(who.clone());
            if let Some(role) = role_opt {
                used_roles.insert(role.clone());
            }
        }
    }
    let (people_table, person_index) = finalize_people_table(&used_people, &spellings);
    let roles_vec: Vec<String> = used_roles.into_iter().collect();
    let role_index: HashMap<&str, usize> = roles_vec
        .iter()
        .enumerate()
        .map(|(i, r)| (r.as_str(), i))
        .collect();

    // §13.9.3 `l`: track lists encoded as `[normalised_title, unit]`.
    let encoded_lists: Vec<Vec<(String, i64)>> = ordered_lists
        .iter()
        .map(|(seq, _)| {
            seq.iter()
                .map(|(title, rec)| {
                    let unit = unit_index.get(rec.as_str()).copied().unwrap_or(0);
                    (title.clone(), unit)
                })
                .collect()
        })
        .collect();

    // §13.9.4 / §15.2 `c` and `cr`.
    let mut grouped_c: BTreeMap<&'static str, GroupedMbClass> = BTreeMap::new();
    for ((code, who, role_opt), recs) in &rec_credits {
        let Some(&p_idx) = person_index.get(who.as_str()) else {
            continue;
        };
        let mut units: Vec<i64> = recs
            .iter()
            .filter_map(|&rec| unit_index.get(rec).copied())
            .collect();
        units.sort_unstable();
        units.dedup();
        let role_set = grouped_c
            .entry(*code)
            .or_default()
            .entry(p_idx)
            .or_default()
            .entry(units)
            .or_default();
        if let Some(role) = role_opt
            && let Some(&r_idx) = role_index.get(role.as_str())
        {
            role_set.insert(r_idx);
        }
    }

    let mut c_map: BTreeMap<String, Vec<MbRecordingEntry>> = BTreeMap::new();
    let mut cr_map: MbRoleMap = BTreeMap::new();
    for (code, by_person) in grouped_c {
        let mut entries_with_roles: Vec<MbEntryWithRoles> = Vec::new();
        for (p_idx, by_units) in by_person {
            for (units, role_set) in by_units {
                let r_vec: Vec<usize> = role_set.into_iter().collect();
                entries_with_roles.push(((p_idx, units), r_vec));
            }
        }
        entries_with_roles.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut class_c = Vec::with_capacity(entries_with_roles.len());
        let mut class_cr = Vec::with_capacity(entries_with_roles.len());
        for (entry, r_vec) in entries_with_roles {
            class_c.push(entry);
            class_cr.push(r_vec);
        }
        c_map.insert(code.to_owned(), class_c);
        if options.emit_detail {
            cr_map.insert(code.to_owned(), class_cr);
        }
    }

    // §13.9.5 / §15.2 `r` and `rr`.
    let mut r_rows: Vec<MbReleaseRowEntry> = Vec::new();
    let mut rr_rows: Vec<MbRoleMap> = Vec::new();

    for (list_idx, (_, acc)) in ordered_lists.iter().enumerate() {
        if acc.release_credits.is_empty() {
            continue;
        }
        let mut by_class: BTreeMap<&'static str, BTreeMap<usize, BTreeSet<usize>>> =
            BTreeMap::new();
        for (code, who, role_opt) in &acc.release_credits {
            let Some(&p_idx) = person_index.get(who.as_str()) else {
                continue;
            };
            let role_set = by_class.entry(*code).or_default().entry(p_idx).or_default();
            if let Some(role) = role_opt
                && let Some(&r_idx) = role_index.get(role.as_str())
            {
                role_set.insert(r_idx);
            }
        }
        let mut row_r: MbReleaseCredits = BTreeMap::new();
        let mut row_rr: MbRoleMap = BTreeMap::new();
        for (code, by_person) in by_class {
            let mut people = Vec::with_capacity(by_person.len());
            let mut roles = Vec::with_capacity(by_person.len());
            for (p_idx, role_set) in by_person {
                people.push([p_idx]);
                roles.push(role_set.into_iter().collect());
            }
            row_r.insert(code.to_owned(), people);
            if options.emit_detail {
                row_rr.insert(code.to_owned(), roles);
            }
        }
        r_rows.push((list_idx, row_r));
        if options.emit_detail {
            rr_rows.push(row_rr);
        }
    }

    // §13.9.7 `a`: distinct artist MBIDs of the group's `artist_credit`.
    let acts: Vec<String> = source
        .mb_credit_names
        .get(group.artist_credit.as_str())
        .map(|gids| gids.iter().cloned().collect())
        .unwrap_or_default();

    let (r_roles, cr, rr) = if options.emit_detail {
        (Some(roles_vec), Some(cr_map), Some(rr_rows))
    } else {
        (None, None, None)
    };

    Ok(Some(MbPart {
        r_roles,
        a: acts,
        c: c_map,
        cr,
        format_version: FORMAT_VERSION,
        l: encoded_lists,
        norm_version: NORM_VERSION,
        p: people_table,
        r: r_rows,
        rr,
    }))
}
