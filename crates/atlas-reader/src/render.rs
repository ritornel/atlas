use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use atlas_credits::display_dedup::compute_display_dedup;
use atlas_credits::roles::RoleClass;
use atlas_credits::{DiscogsPart, MbPart};
use atlas_format::caps::{MAX_CREDITS_EMIT, MAX_URLS_EMIT};
use atlas_format::records::{
    AcousticBrainzRecord, AlbumRecord, GidRedirectRecord, MuziekwebRecord, PersonRecord,
    RedirectRecord, WikiRecord,
};
use atlas_format::registry::NamespaceId;

use crate::{OfflineArchive, ReaderError};

/// Render a verified plain-text album card for `m:<rg_uuid>`, `dm:<id>`,
/// `dr:<id>`, or a redirected release key `r:<rel_uuid>` (following explicit or
/// derived `dm:`/`dr:`/`r:` redirects and `m:` GID redirects).
///
/// All strings are emitted strictly as plain text with zero HTML/Markdown/BBCode
/// interpretation. The credit block is a diagnostic per-scope summary of the
/// stored `mb_p`/`dc_p` parts using display-only `mb_vs_dc` person
/// deduplication (`atlas_credits::display_dedup`); full multi-edition merging
/// is left to a hub, which does it against the listener's own track list.
pub fn render_album_card(archive: &OfflineArchive, raw_key: &str) -> Result<String, ReaderError> {
    let key = resolve_album_key(archive, raw_key)?;
    let album: AlbumRecord = archive
        .get_json(NamespaceId::Albums, key.as_bytes())?
        .ok_or_else(|| ReaderError::NotFound(key.clone()))?;

    let mut out = String::new();

    let _ = writeln!(out, "ALBUM: {}", album.t);
    let _ = writeln!(out, "Key:   {key}");
    if !album.ac.is_empty() {
        let artists: Vec<String> = album
            .ac
            .iter()
            .map(|a| format!("{} [{}]", a.n, a.id))
            .collect();
        let _ = writeln!(out, "Artist: {}", artists.join(", "));
    }
    let mut meta_parts = Vec::new();
    if let Some(y) = album.y {
        meta_parts.push(format!("Year: {y}"));
    }
    if let Some(ref pt) = album.pt {
        meta_parts.push(format!("Type: {pt}"));
    }
    if !album.st.is_empty() {
        meta_parts.push(format!("Secondary: {}", album.st.join(", ")));
    }
    if !meta_parts.is_empty() {
        let _ = writeln!(out, "{}", meta_parts.join(" | "));
    }
    if let Some(ref dl) = album.dl {
        let _ = writeln!(out, "Derived link: {} ({})", dl.dc_id, dl.tier);
    }

    if !album.g.is_empty() || !album.s.is_empty() {
        if !album.g.is_empty() {
            let _ = writeln!(out, "Genres: {}", album.g.join(", "));
        }
        if !album.s.is_empty() {
            let _ = writeln!(out, "Styles: {}", album.s.join(", "));
        }
    }

    // Studios (Discogs st_co + MusicBrainz mb_x.places)
    let mut studios = Vec::new();
    for s in &album.st_co {
        studios.push(format!("{} ({})", s.n, s.k));
    }
    if let Some(ref mb_x) = album.mb_x {
        for p in &mb_x.places {
            let area = p
                .area
                .as_deref()
                .map(|a| format!(", {a}"))
                .unwrap_or_default();
            studios.push(format!("{} ({}{})", p.n, p.k, area));
        }
    }
    if !studios.is_empty() {
        let _ = writeln!(out, "\nStudios:");
        for st in studios {
            let _ = writeln!(out, "  - {st}");
        }
    }

    // Tracklist + optional Layer 2 AcousticBrainz audio stats
    let has_ab = archive.has_namespace(NamespaceId::Layer2AcousticBrainz);
    if !album.tr.is_empty() {
        let _ = writeln!(out, "\nTracks ({}):", album.tr.len());
        let mut bpm_vals = Vec::new();
        let mut loud_vals = Vec::new();
        for tr in &album.tr {
            let pos = match (tr.d, tr.p) {
                (Some(d), Some(p)) => format!("{d}.{p:02}"),
                (None, Some(p)) => format!("{p:02}"),
                _ => "--".into(),
            };
            let dur = tr.ds.map(format_ds).unwrap_or_else(|| "--:--".into());
            let mut ab_note = String::new();
            if has_ab && let Some(ref rec_id) = tr.rec {
                let rec_key = format!("rec:{rec_id}");
                if let Some(ab) = archive.get_json::<AcousticBrainzRecord>(
                    NamespaceId::Layer2AcousticBrainz,
                    rec_key.as_bytes(),
                )? {
                    if let Some(bpm) = ab.bpm {
                        bpm_vals.push(bpm);
                    }
                    if let Some(l) = ab.loudness {
                        loud_vals.push(l);
                    }
                    ab_note = format_ab_inline(&ab);
                }
            }
            let _ = writeln!(out, "  {pos}  {}  ({dur}){ab_note}", tr.t);
        }
        if !bpm_vals.is_empty() || !loud_vals.is_empty() {
            let _ = write!(out, "  Audio stats (AcousticBrainz CC0):");
            if !bpm_vals.is_empty() {
                let avg_bpm = bpm_vals.iter().sum::<f64>() / bpm_vals.len() as f64;
                let _ = write!(out, " avg BPM {:.1}", avg_bpm);
            }
            if !loud_vals.is_empty() {
                let avg_l = loud_vals.iter().sum::<f64>() / loud_vals.len() as f64;
                let _ = write!(out, " | avg loudness {avg_l:.2}");
            }
            let _ = writeln!(out);
        }
    }

    // Credits (`mb_p` + `dc_p` with 1-album display-only `mb_vs_dc` dedup)
    if album.mb_p.is_some() || album.dc_p.is_some() {
        render_credit_parts(&mut out, album.mb_p.as_ref(), album.dc_p.as_ref());
    }

    // Layer 2: Muziekweb (ODC-By 1.0)
    if archive.has_namespace(NamespaceId::Layer2Muziekweb)
        && let Some(mw) =
            archive.get_json::<MuziekwebRecord>(NamespaceId::Layer2Muziekweb, key.as_bytes())?
    {
        let mw_vocab = load_mw_genre_vocab(archive)?;
        let _ = writeln!(out, "\nMuziekweb Overlay:");
        if !mw.genres.is_empty() {
            let labels: Vec<String> = mw
                .genres
                .iter()
                .map(|g| {
                    mw_vocab
                        .get(g)
                        .map(|lbl| format!("{lbl} ({g})"))
                        .unwrap_or_else(|| g.clone())
                })
                .collect();
            let _ = writeln!(out, "  Genres: {}", labels.join(", "));
        }
        if !mw.performers.is_empty() {
            let names: Vec<String> = mw
                .performers
                .iter()
                .map(|p| format!("{} [{}]", p.n, p.mw_id))
                .collect();
            let _ = writeln!(out, "  Performers: {}", names.join(", "));
        }
        let url = mw.mw_url.as_deref().unwrap_or("https://www.muziekweb.nl/");
        let _ = writeln!(
            out,
            "  Attribution: Data: Muziekweb ({url}) | License: ODC-By 1.0 \
             (https://opendatacommons.org/licenses/by/1-0/) | ID: {}",
            mw.mw_id
        );
    }

    // Layer 3: Wikipedia (CC BY-SA 4.0)
    let album_qid = album.qid.or_else(|| extract_qid_from_urls(&album.urls));
    if let Some(qid) = album_qid
        && archive.has_namespace(NamespaceId::Layer3Wiki)
    {
        let wiki_key = format!("q:{qid}");
        if let Some(wiki) =
            archive.get_json::<WikiRecord>(NamespaceId::Layer3Wiki, wiki_key.as_bytes())?
        {
            append_wiki_section(&mut out, &wiki);
        }
    }

    if !album.urls.is_empty() {
        let _ = writeln!(out, "\nLinks:");
        for u in &album.urls {
            let _ = writeln!(out, "  - {}: {}", u.k, u.u);
        }
    }

    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum CreditScope {
    AlbumWide,
    Tracks(BTreeSet<String>),
    UnmappedTracks,
}

#[derive(Default)]
struct ScopeCreditAcc {
    from_mb: bool,
    from_dc: bool,
    roles: BTreeSet<String>,
}

#[derive(Default)]
struct PersonClassCredits {
    name: String,
    by_scope: BTreeMap<CreditScope, ScopeCreditAcc>,
}

fn render_credit_parts(out: &mut String, mb_p: Option<&MbPart>, dc_p: Option<&DiscogsPart>) {
    let dedup = compute_display_dedup(mb_p, dc_p);
    // class -> canonical_person_key -> per-scope credits
    let mut by_class: BTreeMap<RoleClass, BTreeMap<String, PersonClassCredits>> = BTreeMap::new();

    if let Some(mb) = mb_p {
        let roles_tbl = mb.r_roles.as_deref().unwrap_or(&[]);
        // Track unit -> track title map from first list in `mb.l` (fallback display).
        let mut unit_title: BTreeMap<i64, &str> = BTreeMap::new();
        for list in &mb.l {
            for (title, unit) in list {
                unit_title.entry(*unit).or_insert(title.as_str());
            }
        }

        for (code, entries) in &mb.c {
            let Some(class) = RoleClass::from_code(code) else {
                continue;
            };
            let role_rows = mb.cr.as_ref().and_then(|m| m.get(code));
            for (idx, (p_idx, units)) in entries.iter().enumerate() {
                let Some((pkey, pname, _)) = mb.p.get(*p_idx) else {
                    continue;
                };
                let mut tracks = BTreeSet::new();
                for u in units {
                    if let Some(t) = unit_title.get(u) {
                        tracks.insert((*t).to_owned());
                    }
                }
                let scope = if tracks.is_empty() {
                    CreditScope::UnmappedTracks
                } else {
                    CreditScope::Tracks(tracks)
                };
                let person = by_class
                    .entry(class)
                    .or_default()
                    .entry(pkey.clone())
                    .or_default();
                if person.name.is_empty() {
                    person.name = pname.clone();
                }
                let acc = person.by_scope.entry(scope).or_default();
                acc.from_mb = true;
                if let Some(ridxs) = role_rows.and_then(|rows| rows.get(idx)) {
                    for &ri in ridxs {
                        if let Some(rstr) = roles_tbl.get(ri) {
                            acc.roles.insert(rstr.clone());
                        }
                    }
                }
            }
        }

        for (row_idx, (_, rel_map)) in mb.r.iter().enumerate() {
            let rr_map = mb.rr.as_ref().and_then(|v| v.get(row_idx));
            for (code, entries) in rel_map {
                let Some(class) = RoleClass::from_code(code) else {
                    continue;
                };
                let role_rows = rr_map.and_then(|m| m.get(code));
                for (idx, &[p_idx]) in entries.iter().enumerate() {
                    let Some((pkey, pname, _)) = mb.p.get(p_idx) else {
                        continue;
                    };
                    let person = by_class
                        .entry(class)
                        .or_default()
                        .entry(pkey.clone())
                        .or_default();
                    if person.name.is_empty() {
                        person.name = pname.clone();
                    }
                    let acc = person.by_scope.entry(CreditScope::AlbumWide).or_default();
                    acc.from_mb = true;
                    if let Some(ridxs) = role_rows.and_then(|rows| rows.get(idx)) {
                        for &ri in ridxs {
                            if let Some(rstr) = roles_tbl.get(ri) {
                                acc.roles.insert(rstr.clone());
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some(dc) = dc_p {
        let roles_tbl = dc.r_roles.as_deref().unwrap_or(&[]);
        // Pick the modal (largest edition count) `(t_idx, s_idx)` pair for diagnostic display.
        let modal =
            dc.e.iter()
                .max_by(|a, b| a.2.cmp(&b.2).then_with(|| b.0.cmp(&a.0)));
        if let Some(&(t_idx, s_idx, _)) = modal
            && let Some(sheet) = dc.s.get(s_idx)
        {
            let tlist = dc.t.get(t_idx).map(Vec::as_slice).unwrap_or(&[]);
            let sr_sheet = dc.sr.as_ref().and_then(|v| v.get(s_idx));
            for (code, entries) in sheet {
                let Some(class) = RoleClass::from_code(code) else {
                    continue;
                };
                let role_rows = sr_sheet.and_then(|m| m.get(code));
                for (idx, (p_idx, places_opt)) in entries.iter().enumerate() {
                    let Some((raw_key, pname, _)) = dc.p.get(*p_idx) else {
                        continue;
                    };
                    let scope = match places_opt {
                        None => CreditScope::AlbumWide,
                        Some(places) => {
                            let mut tracks = BTreeSet::new();
                            for &pl in places {
                                if pl >= 0
                                    && let Some(title) = tlist.get(pl as usize)
                                    && !title.is_empty()
                                {
                                    tracks.insert(title.clone());
                                }
                            }
                            if tracks.is_empty() {
                                CreditScope::UnmappedTracks
                            } else {
                                CreditScope::Tracks(tracks)
                            }
                        }
                    };
                    let canon_key = dedup.resolve(raw_key).to_owned();
                    let person = by_class
                        .entry(class)
                        .or_default()
                        .entry(canon_key)
                        .or_default();
                    if person.name.is_empty() {
                        person.name = pname.clone();
                    }
                    let acc = person.by_scope.entry(scope).or_default();
                    acc.from_dc = true;
                    if let Some(ridxs) = role_rows.and_then(|rows| rows.get(idx)) {
                        for &ri in ridxs {
                            if let Some(rstr) = roles_tbl.get(ri) {
                                acc.roles.insert(rstr.clone());
                            }
                        }
                    }
                }
            }
        }
    }

    if by_class.is_empty() {
        return;
    }

    let _ = writeln!(
        out,
        "\nCredits (diagnostic summary; a hub merges the editions against the \
         listener's tracklist):"
    );
    for class in RoleClass::ALL {
        let Some(people) = by_class.get(&class) else {
            continue;
        };
        let label = role_class_label(class);
        let _ = writeln!(out, "  {label}:");
        for person in people.values() {
            for (scope, acc) in &person.by_scope {
                let src = match (acc.from_mb, acc.from_dc) {
                    (true, true) => "MB+DC",
                    (true, false) => "MB",
                    (false, true) => "DC",
                    (false, false) => "?",
                };
                let role_str = if acc.roles.is_empty() {
                    String::new()
                } else {
                    let list: Vec<&str> = acc.roles.iter().map(String::as_str).collect();
                    format!(" [{}]", list.join(", "))
                };
                let scope_str = match scope {
                    CreditScope::AlbumWide => String::new(),
                    CreditScope::Tracks(tracks) => {
                        let list: Vec<&str> = tracks.iter().map(String::as_str).collect();
                        format!(" (tracks: {})", list.join(", "))
                    }
                    CreditScope::UnmappedTracks => " (tracks: unmapped)".to_owned(),
                };
                let _ = writeln!(out, "    - {}{role_str}{scope_str} [{src}]", person.name);
            }
        }
    }
}

fn role_class_label(class: RoleClass) -> &'static str {
    match class {
        RoleClass::Producer => "Producer",
        RoleClass::Writer => "Writer",
        RoleClass::Player => "Player",
        RoleClass::Recording => "Recording",
        RoleClass::Mixing => "Mixing",
        RoleClass::Mastering => "Mastering",
        RoleClass::Artwork => "Artwork",
        RoleClass::Pressing => "Pressing",
        RoleClass::Business => "Business",
    }
}

fn format_role_code_or_raw(raw: &str) -> &str {
    match RoleClass::from_code(raw) {
        Some(class) => role_class_label(class),
        None => raw,
    }
}

/// Render a verified plain-text person/artist card for `a:<uuid>`, `ma:<uuid>`,
/// or `da:<id>`.
pub fn render_person_card(archive: &OfflineArchive, raw_key: &str) -> Result<String, ReaderError> {
    let key = resolve_person_key(archive, raw_key)?;
    let person: PersonRecord = archive
        .get_json(NamespaceId::People, key.as_bytes())?
        .ok_or_else(|| ReaderError::NotFound(key.clone()))?;

    let mut out = String::new();
    let _ = writeln!(out, "PERSON: {}", person.n);
    let _ = writeln!(out, "Key:    {key}");
    if let Some(ref sn) = person.sn {
        let _ = writeln!(out, "Sort:   {sn}");
    }
    if !person.nv.is_empty() {
        let shown: Vec<&str> = person.nv.iter().take(12).map(String::as_str).collect();
        let _ = writeln!(out, "Name variations: {}", shown.join(", "));
    }
    let mut meta_parts = Vec::new();
    if let Some(ref ty) = person.ty {
        meta_parts.push(format!("Type: {ty}"));
    }
    if let Some(ref ar) = person.ar {
        meta_parts.push(format!("Area: {ar}"));
    }
    if let Some(ref ls) = person.ls {
        let span = format!(
            "{}..{}",
            ls.b.as_deref().unwrap_or("?"),
            ls.e.as_deref()
                .unwrap_or(if ls.ended { "?" } else { "present" })
        );
        meta_parts.push(format!("Active: {span}"));
    }
    if person.special_purpose {
        meta_parts.push("Special-Purpose Sentinel".into());
    }
    if !meta_parts.is_empty() {
        let _ = writeln!(out, "{}", meta_parts.join(" | "));
    }

    if let Some(ref p18) = person.p18 {
        let _ = writeln!(
            out,
            "Portrait (Wikimedia Commons P18 CC0 pointer; fetch attribution separately): {p18}"
        );
    }

    if !person.dg.is_empty() || !person.mc.is_empty() || !person.dc.is_empty() {
        let _ = writeln!(
            out,
            "Summary: {} discography entries | {} MB credits | {} DC credits",
            person.dg.len(),
            person.mc.len(),
            person.dc.len()
        );
    }
    if person.truncated {
        let full = lists_at_their_cap(&person);
        let which = if full.is_empty() {
            String::new()
        } else {
            format!(". At their cap: {}", full.join(", "))
        };
        let _ = writeln!(out, "Truncated: something was cut{which}");
    }

    if let Some(ref g) = person.dc_g {
        let _ = writeln!(
            out,
            "Discogs graph: {} members | {} groups | {} aliases",
            g.m.len(),
            g.g.len(),
            g.a.len()
        );
    }
    if !person.rel_mb.is_empty() {
        let _ = writeln!(out, "MB artist relations: {}", person.rel_mb.len());
    }

    if !person.dg.is_empty() {
        let _ = writeln!(out, "\nDiscography (first 10 of {}):", person.dg.len());
        for entry in person.dg.iter().take(10) {
            let title = entry.get("t").and_then(|v| v.as_str()).unwrap_or("?");
            let yr = entry
                .get("y")
                .and_then(|v| v.as_i64())
                .map(|y| format!(" ({y})"))
                .unwrap_or_default();
            let id = entry.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let _ = writeln!(out, "  - {title}{yr} [{id}]");
        }
    }
    if !person.mc.is_empty() {
        let mb_lts = load_mb_u32_vocab(archive, "vocab_mb_link_types")?;
        let _ = writeln!(out, "\nMB Credits (first 10 of {}):", person.mc.len());
        for entry in person.mc.iter().take(10) {
            let title = entry.get("t").and_then(|v| v.as_str()).unwrap_or("?");
            let yr = entry
                .get("y")
                .and_then(|v| v.as_i64())
                .map(|y| format!(" ({y})"))
                .unwrap_or_default();
            let role = if let Some(rc) = entry.get("r").and_then(|v| v.as_str()) {
                format_role_code_or_raw(rc).to_owned()
            } else {
                let lt_num = entry.get("lt").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                mb_lts
                    .get(&lt_num)
                    .cloned()
                    .unwrap_or_else(|| format!("lt={lt_num}"))
            };
            let _ = writeln!(out, "  - {role}: {title}{yr}");
        }
    }
    if !person.dc.is_empty() {
        let _ = writeln!(out, "\nDC Credits (first 10 of {}):", person.dc.len());
        for entry in person.dc.iter().take(10) {
            let title = entry.get("t").and_then(|v| v.as_str()).unwrap_or("?");
            let yr = entry
                .get("y")
                .and_then(|v| v.as_i64())
                .map(|y| format!(" ({y})"))
                .unwrap_or_default();
            let role_raw = entry.get("r").and_then(|v| v.as_str()).unwrap_or("?");
            let role = format_role_code_or_raw(role_raw);
            let _ = writeln!(out, "  - {role}: {title}{yr}");
        }
    }

    // Layer 3: Wikipedia biography & cited influences (CC BY-SA 4.0)
    if let Some(qid) = person.qid
        && archive.has_namespace(NamespaceId::Layer3Wiki)
    {
        let wiki_key = format!("q:{qid}");
        if let Some(wiki) =
            archive.get_json::<WikiRecord>(NamespaceId::Layer3Wiki, wiki_key.as_bytes())?
        {
            append_wiki_section(&mut out, &wiki);
        }
    }

    if !person.urls.is_empty() {
        let _ = writeln!(out, "\nLinks:");
        for u in &person.urls {
            let _ = writeln!(out, "  - {}: {}", u.k, u.u);
        }
    }

    Ok(out)
}

/// The lists that are as long as the compiler lets them get. A truncated record does not say
/// what was cut, and it can only be one of these.
fn lists_at_their_cap(person: &PersonRecord) -> Vec<String> {
    [
        ("discography", person.dg.len(), MAX_CREDITS_EMIT),
        ("MB credits", person.mc.len(), MAX_CREDITS_EMIT),
        ("DC credits", person.dc.len(), MAX_CREDITS_EMIT),
        ("name variations", person.nv.len(), MAX_CREDITS_EMIT),
        ("links", person.urls.len(), MAX_URLS_EMIT),
    ]
    .into_iter()
    .filter(|&(_, len, cap)| len >= cap)
    .map(|(name, _, cap)| format!("{name} ({cap})"))
    .collect()
}

const MAX_REDIRECT_HOPS: usize = 8;

fn resolve_album_key(archive: &OfflineArchive, raw_key: &str) -> Result<String, ReaderError> {
    let mut cur = raw_key.to_string();
    let mut seen = BTreeSet::new();
    seen.insert(cur.clone());

    for _ in 0..MAX_REDIRECT_HOPS {
        let next = if cur.starts_with("r:") && archive.has_namespace(NamespaceId::Redirects) {
            archive
                .get_json::<RedirectRecord>(NamespaceId::Redirects, cur.as_bytes())?
                .and_then(|redir| redir.rg.map(|rg| format!("m:{rg}")).or(redir.to))
        } else if (cur.starts_with("dm:") || cur.starts_with("dr:"))
            && archive.has_namespace(NamespaceId::Redirects)
        {
            archive
                .get_json::<RedirectRecord>(NamespaceId::Redirects, cur.as_bytes())?
                .and_then(|redir| redir.to)
        } else if let Some(rg_uuid) = cur.strip_prefix("m:")
            && archive.has_namespace(NamespaceId::GidRedirects)
        {
            let gid_key = format!("g:{rg_uuid}");
            archive
                .get_json::<GidRedirectRecord>(NamespaceId::GidRedirects, gid_key.as_bytes())?
                .map(|redir| format!("m:{}", redir.to))
        } else {
            None
        };

        let Some(target) = next else {
            return Ok(cur);
        };
        if !seen.insert(target.clone()) {
            return Err(ReaderError::RedirectLoop(raw_key.to_string()));
        }
        cur = target;
    }

    Err(ReaderError::RedirectLoop(raw_key.to_string()))
}

fn resolve_person_key(archive: &OfflineArchive, raw_key: &str) -> Result<String, ReaderError> {
    let normalized = if let Some(uuid) = raw_key.strip_prefix("ma:") {
        format!("a:{uuid}")
    } else {
        raw_key.to_string()
    };

    if normalized.starts_with("da:")
        && archive.has_namespace(NamespaceId::Redirects)
        && let Some(redir) =
            archive.get_json::<RedirectRecord>(NamespaceId::Redirects, normalized.as_bytes())?
        && let Some(to) = redir.to
    {
        return Ok(to);
    }
    if normalized.starts_with("a:")
        && archive.has_namespace(NamespaceId::GidRedirects)
        && let Some(redir) = archive
            .get_json::<GidRedirectRecord>(NamespaceId::GidRedirects, normalized.as_bytes())?
    {
        return Ok(format!("a:{}", redir.to));
    }
    Ok(normalized)
}

fn append_wiki_section(out: &mut String, wiki: &WikiRecord) {
    let _ = writeln!(out, "\nWikipedia Summary:");
    if let Some(ref desc) = wiki.desc {
        let _ = writeln!(out, "  Description: {desc}");
    }
    if let Some(ref summary) = wiki.summary {
        let _ = writeln!(out, "  {summary}");
    }
    if !wiki.infobox.is_empty() {
        let _ = writeln!(out, "  Infobox:");
        for (k, v) in &wiki.infobox {
            let _ = writeln!(out, "    {k}: {v}");
        }
    }
    if !wiki.inf_in.is_empty() {
        let ids: Vec<String> = wiki.inf_in.iter().map(|q| format!("Q{q}")).collect();
        let _ = writeln!(out, "  Influenced by: {}", ids.join(", "));
    }
    if !wiki.inf_out.is_empty() {
        let ids: Vec<String> = wiki.inf_out.iter().map(|q| format!("Q{q}")).collect();
        let _ = writeln!(out, "  Influenced: {}", ids.join(", "));
    }
    let _ = writeln!(
        out,
        "  TASL Attribution: \"{}\" | {} | rev {} ({}) | {}",
        wiki.tasl.title,
        wiki.tasl.url,
        wiki.tasl.rev_id,
        wiki.tasl.date_modified,
        wiki.tasl.license_id
    );
}

fn extract_qid_from_urls(urls: &[atlas_format::records::UrlEntry]) -> Option<u32> {
    for u in urls {
        if u.k == "wikidata"
            && let Some(tail) = u.u.rsplit('/').next()
            && let Some(digits) = tail.strip_prefix('Q')
            && let Ok(qid) = digits.parse::<u32>()
        {
            return Some(qid);
        }
    }
    None
}

fn load_mb_u32_vocab(
    archive: &OfflineArchive,
    label: &str,
) -> Result<BTreeMap<u32, String>, ReaderError> {
    let Some(bytes) = archive.get_vocab_bytes(label)? else {
        return Ok(BTreeMap::new());
    };
    let raw: BTreeMap<String, serde_json::Value> = serde_json::from_slice(&bytes).map_err(|e| {
        ReaderError::Format(atlas_format::AtlasFormatError::InvalidJson(e.to_string()))
    })?;
    let mut out = BTreeMap::new();
    for (k, v) in raw {
        if let Ok(id) = k.parse::<u32>() {
            let name = v
                .as_str()
                .map(ToString::to_string)
                .or_else(|| {
                    v.get("name")
                        .and_then(serde_json::Value::as_str)
                        .map(ToString::to_string)
                })
                .unwrap_or_else(|| v.to_string());
            out.insert(id, name);
        }
    }
    Ok(out)
}

fn load_mw_genre_vocab(archive: &OfflineArchive) -> Result<BTreeMap<String, String>, ReaderError> {
    let Some(bytes) = archive.get_vocab_bytes("vocab_mw_genres")? else {
        return Ok(BTreeMap::new());
    };
    let raw: BTreeMap<String, serde_json::Value> = serde_json::from_slice(&bytes).map_err(|e| {
        ReaderError::Format(atlas_format::AtlasFormatError::InvalidJson(e.to_string()))
    })?;
    let mut out = BTreeMap::new();
    for (k, v) in raw {
        let label = v
            .as_str()
            .map(ToString::to_string)
            .or_else(|| {
                v.get("en")
                    .or_else(|| v.get("nl"))
                    .and_then(serde_json::Value::as_str)
                    .map(ToString::to_string)
            })
            .unwrap_or_else(|| v.to_string());
        out.insert(k, label);
    }
    Ok(out)
}

fn format_ds(ds: u32) -> String {
    let secs = (ds + 5) / 10;
    format!("{}:{:02}", secs / 60, secs % 60)
}

fn format_ab_inline(ab: &AcousticBrainzRecord) -> String {
    let mut parts = Vec::new();
    if let Some(bpm) = ab.bpm {
        parts.push(format!("{bpm:.0} BPM"));
    }
    if let (Some(k), Some(sc)) = (&ab.key, &ab.scale) {
        parts.push(format!("{k} {sc}"));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" [{}]", parts.join(", "))
    }
}
